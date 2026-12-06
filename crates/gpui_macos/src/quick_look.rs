use crate::events::parse_keystroke;
use gpui::{KeybindingKeystroke, Keystroke};
use objc2::{
    Message,
    ffi::{
        OBJC_ASSOCIATION_RETAIN_NONATOMIC, class_addProtocol, objc_getAssociatedObject,
        objc_setAssociatedObject,
    },
    msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, AnyProtocol, Bool, ClassBuilder, Sel},
    sel,
};
use objc2_app_kit::{NSEvent, NSEventType};
use objc2_foundation::{NSBundle, NSInteger, NSURL, ns_string};
use std::{cell::RefCell, ptr, sync::LazyLock};

static PANEL_CLASS: LazyLock<Option<&'static AnyClass>> = LazyLock::new(|| {
    let bundle = NSBundle::bundleWithPath(ns_string!(
        "/System/Library/Frameworks/QuickLookUI.framework"
    ))?;
    let panel_class = bundle.classNamed(ns_string!("QLPreviewPanel"))?;
    let view_class = AnyClass::get(c"GPUIView")?;
    // The protocols don't exist until classNamed: has loaded QuickLookUI.
    for name in [c"QLPreviewPanelDataSource", c"QLPreviewPanelDelegate"] {
        let protocol = AnyProtocol::get(name)?;
        // SAFETY: add_view_methods implements both protocols on GPUIView.
        if !view_class.conforms_to(protocol)
            && !unsafe { class_addProtocol(ptr::from_ref(view_class).cast_mut(), protocol) }
                .as_bool()
        {
            return None;
        }
    }
    Some(panel_class)
});

thread_local! {
    // The panel is shared and one view controls it at a time, so one set of keystrokes is enough.
    static DISMISS_KEYSTROKES: RefCell<Vec<KeybindingKeystroke>> = const { RefCell::new(Vec::new()) };
}

// The URL lives on the view rather than in MacWindowState because AppKit calls the
// methods below while the state lock may already be held.
static PREVIEW_ITEM_KEY: u8 = 0;

fn set_item(view: &AnyObject, url: Option<&NSURL>) {
    // SAFETY: main thread only. The association retains the URL until it is replaced
    // or the view is deallocated.
    unsafe {
        objc_setAssociatedObject(
            ptr::from_ref(view).cast_mut(),
            (&raw const PREVIEW_ITEM_KEY).cast(),
            url.map_or(ptr::null_mut(), |url| ptr::from_ref(url).cast_mut().cast()),
            OBJC_ASSOCIATION_RETAIN_NONATOMIC,
        );
    }
}

fn item(view: &AnyObject) -> *const AnyObject {
    unsafe { objc_getAssociatedObject(view, (&raw const PREVIEW_ITEM_KEY).cast()) }
}

pub(super) fn add_view_methods(view: &mut ClassBuilder) {
    // SAFETY: the signatures match the NSResponder, QLPreviewPanelDataSource and
    // QLPreviewPanelDelegate declarations of these methods.
    unsafe {
        view.add_method(
            sel!(acceptsPreviewPanelControl:),
            accepts as extern "C" fn(_, _, _) -> _,
        );
        view.add_method(
            sel!(beginPreviewPanelControl:),
            begin as extern "C" fn(_, _, _),
        );
        view.add_method(sel!(endPreviewPanelControl:), end as extern "C" fn(_, _, _));
        view.add_method(
            sel!(numberOfPreviewItemsInPreviewPanel:),
            count as extern "C" fn(_, _, _) -> _,
        );
        view.add_method(
            sel!(previewPanel:previewItemAtIndex:),
            item_at as extern "C" fn(_, _, _, _) -> _,
        );
        view.add_method(
            sel!(previewPanel:handleEvent:),
            handle_event as extern "C" fn(_, _, _, _) -> _,
        );
    }
}

fn controls_panel(view: &AnyObject, panel: &AnyObject) -> bool {
    let controller: *const AnyObject = unsafe { msg_send![panel, currentController] };
    ptr::eq(controller, view)
}

pub(super) fn show(view: &AnyObject, url: &NSURL, dismiss_keystrokes: Vec<KeybindingKeystroke>) {
    // Opening the panel runs a nested event loop, in which the window can close and
    // release the view.
    let view = view.retain();
    let view = &*view;
    // SAFETY: the caller passes a live GPUIView on the main thread.
    unsafe {
        let window: *mut AnyObject = msg_send![view, window];
        if window.is_null() {
            return;
        }
        let is_key: bool = msg_send![window, isKeyWindow];
        if !is_key {
            return;
        }
        let Some(panel_class) = *PANEL_CLASS else {
            log::warn!("Quick Look preview panel is unavailable");
            return;
        };
        let panel: Retained<AnyObject> = msg_send![panel_class, sharedPreviewPanel];
        let was_visible: bool = msg_send![&*panel, isVisible];
        if was_visible
            && controls_panel(view, &panel)
            && item(view).cast::<NSURL>().as_ref() == Some(url)
        {
            let _: () = msg_send![&*panel, close];
            return;
        }
        // acceptsPreviewPanelControl: requires the item, so set it before updating the controller.
        set_item(view, Some(url));
        let _: () = msg_send![&*panel, updateController];
        if was_visible && !controls_panel(view, &panel) {
            set_item(view, None);
            return;
        }
        // A hidden panel picks its controller only once it is ordered front.
        let _: () = msg_send![&*panel, makeKeyAndOrderFront: view];
        let controller: *const AnyObject = msg_send![&*panel, currentController];
        if ptr::eq(controller, view) {
            DISMISS_KEYSTROKES.set(dismiss_keystrokes);
            let _: () = msg_send![&*panel, reloadData];
        } else {
            set_item(view, None);
            if !was_visible && controller.is_null() {
                let _: () = msg_send![&*panel, close];
            }
        }
    }
}

pub(super) fn window_will_close(view: &AnyObject) {
    let Some(&Some(panel_class)) = LazyLock::get(&PANEL_CLASS) else {
        return;
    };
    set_item(view, None);
    // SAFETY: close_window runs on the main thread while the window still owns the view.
    unsafe {
        let exists: bool = msg_send![panel_class, sharedPreviewPanelExists];
        if exists {
            let panel: Retained<AnyObject> = msg_send![panel_class, sharedPreviewPanel];
            if controls_panel(view, &panel) {
                // The panel doesn't retain its data source or delegate.
                set_data_source_and_delegate(&panel, None);
                // updateController alone can leave an empty panel on screen with this
                // view still installed as its controller.
                let _: () = msg_send![&*panel, close];
                let _: () = msg_send![&*panel, updateController];
            }
        }
    }
}

extern "C" fn accepts(view: &AnyObject, _: Sel, _: &AnyObject) -> Bool {
    Bool::new(!item(view).is_null())
}

extern "C" fn begin(view: &AnyObject, _: Sel, panel: &AnyObject) {
    set_data_source_and_delegate(panel, Some(view));
}

extern "C" fn end(view: &AnyObject, _: Sel, panel: &AnyObject) {
    set_data_source_and_delegate(panel, None);
    set_item(view, None);
}

fn set_data_source_and_delegate(panel: &AnyObject, view: Option<&AnyObject>) {
    unsafe {
        let _: () = msg_send![panel, setDataSource: view];
        let _: () = msg_send![panel, setDelegate: view];
    }
}

extern "C" fn handle_event(view: &AnyObject, _: Sel, panel: &AnyObject, event: &NSEvent) -> Bool {
    if event.r#type() != NSEventType::KeyDown {
        return Bool::NO;
    }
    let is_key: bool = unsafe { msg_send![panel, isKeyWindow] };
    if !is_key || !controls_panel(view, panel) {
        return Bool::NO;
    }
    // close re-enters AppKit, so don't hold the borrow across it.
    let dismiss_keystrokes = DISMISS_KEYSTROKES.with_borrow(Vec::clone);
    Bool::new(handle_dismiss_shortcut(
        &parse_keystroke(event),
        event.isARepeat(),
        &dismiss_keystrokes,
        || unsafe {
            let _: () = msg_send![panel, close];
        },
    ))
}

fn handle_dismiss_shortcut(
    keystroke: &Keystroke,
    is_repeat: bool,
    dismiss_keystrokes: &[KeybindingKeystroke],
    close: impl FnOnce(),
) -> bool {
    if !dismiss_keystrokes
        .iter()
        .any(|dismiss_keystroke| keystroke.should_match(dismiss_keystroke))
    {
        return false;
    }
    if !is_repeat {
        close();
    }
    true
}

extern "C" fn count(view: &AnyObject, _: Sel, _: &AnyObject) -> NSInteger {
    NSInteger::from(!item(view).is_null())
}

extern "C" fn item_at(view: &AnyObject, _: Sel, _: &AnyObject, index: NSInteger) -> *mut AnyObject {
    if index != 0 {
        return ptr::null_mut();
    }
    // SAFETY: the association holds a live NSURL (a QLPreviewItem) or nil.
    unsafe { Retained::retain(item(view).cast_mut()) }
        .map_or(ptr::null_mut(), Retained::autorelease_return)
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2::{rc::autoreleasepool, runtime::NSObject};

    #[test]
    fn quick_look_dismisses_on_its_bindings_and_consumes_repeats() {
        let dismiss_keystrokes = ["cmd-y", "space"].map(|shortcut| {
            KeybindingKeystroke::from_keystroke(Keystroke::parse(shortcut).expect("valid shortcut"))
        });
        for (shortcut, is_repeat, expected_handled, expected_closed) in [
            ("cmd-y", false, true, true),
            ("cmd-y", true, true, false),
            ("space", false, true, true),
            ("space", true, true, false),
            ("cmd-shift-y", false, false, false),
            ("y", false, false, false),
            ("cmd-x", false, false, false),
        ] {
            let keystroke = Keystroke::parse(shortcut).expect("valid shortcut");
            let mut closed = false;
            let handled =
                handle_dismiss_shortcut(&keystroke, is_repeat, &dismiss_keystrokes, || {
                    closed = true
                });
            assert_eq!(
                (handled, closed),
                (expected_handled, expected_closed),
                "{shortcut}, repeat={is_repeat}"
            );
        }
    }

    #[test]
    fn quick_look_keeps_preview_items_scoped_to_their_owner() {
        autoreleasepool(|_| {
            let first = NSObject::new();
            let second = NSObject::new();
            let url = NSURL::from_file_path("/tmp/a #1.txt").unwrap();
            set_item(&first, Some(&url));
            let item_selector = sel!(previewPanel:previewItemAtIndex:);
            assert_eq!(
                item_at(&first, item_selector, &first, 0).cast_const(),
                ptr::from_ref(&*url).cast()
            );
            assert!(item_at(&first, item_selector, &first, 1).is_null());
            assert!(item(&second).is_null());

            set_item(&first, None);
            assert!(item_at(&first, item_selector, &first, 0).is_null());
        });
    }

    #[test]
    fn quick_look_loads_its_panel_and_registers_the_view_protocols() {
        autoreleasepool(|_| {
            let panel_class = PANEL_CLASS.expect("load QuickLookUI");
            assert_eq!(panel_class.name(), c"QLPreviewPanel");
            let view_class = AnyClass::get(c"GPUIView").expect("GPUIView class");
            for name in [c"QLPreviewPanelDataSource", c"QLPreviewPanelDelegate"] {
                let protocol = AnyProtocol::get(name).expect("preview panel protocol");
                assert!(view_class.conforms_to(protocol));
            }
            assert!(
                view_class
                    .instance_method(sel!(previewPanel:handleEvent:))
                    .is_some()
            );
        });
    }
}
