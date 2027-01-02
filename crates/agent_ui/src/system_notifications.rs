use std::collections::HashMap;

use gpui::{App, Global, SharedString, SystemNotification};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct NotificationTag(SharedString);

impl NotificationTag {
    pub(crate) fn new(tag: impl Into<SharedString>) -> Self {
        Self(tag.into())
    }
}

#[derive(Default)]
struct NotificationRouter {
    responses: HashMap<NotificationTag, Box<dyn FnOnce(&mut App)>>,
}

impl Global for NotificationRouter {}

pub(crate) fn show(
    cx: &mut App,
    tag: NotificationTag,
    title: SharedString,
    body: SharedString,
    on_response: impl FnOnce(&mut App) + 'static,
) {
    if !cx.has_global::<NotificationRouter>() {
        cx.set_global(NotificationRouter::default());
        cx.on_system_notification_response(|response, cx| {
            let handler = cx
                .global_mut::<NotificationRouter>()
                .responses
                .remove(&NotificationTag(response.tag));
            if let Some(handler) = handler {
                handler(cx);
            }
        });
    }
    cx.global_mut::<NotificationRouter>()
        .responses
        .insert(tag.clone(), Box::new(on_response));
    cx.show_system_notification(SystemNotification {
        tag: tag.0,
        title,
        body,
        actions: Vec::new(),
    });
}

pub(crate) fn dismiss(cx: &mut App, tag: &NotificationTag) {
    if cx.has_global::<NotificationRouter>() {
        cx.global_mut::<NotificationRouter>().responses.remove(tag);
    }
    cx.dismiss_system_notification(&tag.0).detach();
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use gpui::{SystemNotificationResponse, TestAppContext};

    use super::*;

    #[gpui::test]
    async fn responses_are_routed_by_tag_and_dismissal_removes_handlers(cx: &mut TestAppContext) {
        let responses = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            cx.set_app_identity("dev.zed.Zed", "Zed");
            for tag in ["thread", "terminal", "dismissed"] {
                let responses = responses.clone();
                show(
                    cx,
                    NotificationTag::new(tag),
                    tag.into(),
                    "".into(),
                    move |_| {
                        responses.borrow_mut().push(tag);
                    },
                );
            }
            dismiss(cx, &NotificationTag::new("dismissed"));
        });

        for tag in ["terminal", "dismissed", "thread", "terminal"] {
            cx.platform()
                .simulate_system_notification_response(SystemNotificationResponse {
                    tag: tag.into(),
                    action_id: None,
                });
        }
        assert_eq!(*responses.borrow(), ["terminal", "thread"]);
        assert_eq!(cx.platform().delivered_system_notifications().len(), 2);
    }
}
