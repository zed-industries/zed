use std::rc::Rc;

use gpui::{Action, App, FocusHandle, Window};
use ui::{ContextMenu, Divider, PopoverMenu, Tooltip, prelude::*};

/// A control of a toolbar.
pub enum Tool {
    Button(ToolButton),
    /// A button that opens a list to choose from.
    Menu {
        id: &'static str,
        label: SharedString,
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
    pub label: SharedString,
    pub choose: Rc<dyn Fn(&mut Window, &mut App)>,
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
            Tool::Menu { id, label, choices } => PopoverMenu::new(id)
                .trigger(
                    Button::new((id, 0usize), label)
                        .label_size(LabelSize::Small)
                        .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                )
                .menu(move |window, cx| {
                    let choices = choices.clone();
                    Some(ContextMenu::build(window, cx, move |menu, _, _| {
                        choices.into_iter().fold(menu, |menu, choice| {
                            menu.entry(choice.label, None, move |window, cx| {
                                (choice.choose)(window, cx)
                            })
                        })
                    }))
                })
                .into_any_element(),
        }
    }
}
