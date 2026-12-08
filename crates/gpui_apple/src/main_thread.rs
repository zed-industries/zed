use core_foundation_sys::runloop::{
    CFRunLoopAddSource, CFRunLoopGetMain, CFRunLoopSourceContext, CFRunLoopSourceCreate,
    CFRunLoopSourceRef, CFRunLoopSourceSignal, CFRunLoopWakeUp, kCFRunLoopCommonModes,
};
use gpui::RunnableVariant;
use std::{
    cell::Cell,
    collections::VecDeque,
    ffi::c_void,
    ptr,
    sync::{Mutex, OnceLock, PoisonError},
};

static RUNNABLES: Queue<RunnableVariant> = Queue::new();
static SOURCE: OnceLock<Source> = OnceLock::new();

pub(crate) fn dispatch(runnable: RunnableVariant) {
    if RUNNABLES.push(runnable) {
        wake();
    }
}

fn wake() {
    let source = SOURCE.get_or_init(Source::new);
    unsafe {
        CFRunLoopSourceSignal(source.0);
        CFRunLoopWakeUp(CFRunLoopGetMain());
    }
}

extern "C" fn perform(_info: *const c_void) {
    drain(&RUNNABLES, crate::dispatcher::run, wake);
}

struct Source(CFRunLoopSourceRef);

unsafe impl Send for Source {}
unsafe impl Sync for Source {}

impl Source {
    fn new() -> Self {
        let mut context = CFRunLoopSourceContext {
            version: 0,
            info: ptr::null_mut(),
            retain: None,
            release: None,
            copyDescription: None,
            equal: None,
            hash: None,
            schedule: None,
            cancel: None,
            perform,
        };
        unsafe {
            let source = CFRunLoopSourceCreate(ptr::null(), 0, &mut context);
            CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopCommonModes);
            Self(source)
        }
    }
}

struct Queue<T> {
    items: Mutex<VecDeque<T>>,
}

impl<T> Queue<T> {
    const fn new() -> Self {
        Self {
            items: Mutex::new(VecDeque::new()),
        }
    }

    fn push(&self, item: T) -> bool {
        let mut items = self.items.lock().unwrap_or_else(PoisonError::into_inner);
        items.push_back(item);
        items.len() == 1
    }

    fn take(&self) -> VecDeque<T> {
        std::mem::take(&mut *self.items.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn is_empty(&self) -> bool {
        self.items
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }
}

thread_local! {
    static DRAINING: Cell<bool> = const { Cell::new(false) };
    static MISSED: Cell<bool> = const { Cell::new(false) };
}

fn drain<T>(queue: &Queue<T>, mut run: impl FnMut(T), wake: impl FnOnce()) {
    if DRAINING.replace(true) {
        MISSED.set(true);
        return;
    }
    for item in queue.take() {
        run(item);
    }
    DRAINING.set(false);
    if MISSED.replace(false) && !queue.is_empty() {
        wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn only_the_first_item_of_an_empty_queue_asks_for_a_wake() {
        let queue = Queue::new();
        assert!(queue.push(1), "an empty queue has no wake on its way");
        assert!(!queue.push(2), "the first item's wake runs this one too");
        drain(&queue, |_| {}, || panic!("nothing was missed"));
        assert!(queue.push(3), "a drained queue is empty again");
    }

    #[test]
    fn drain_runs_items_in_the_order_they_came() {
        let queue = Queue::new();
        for item in 1..=3 {
            queue.push(item);
        }
        let mut ran = Vec::new();
        drain(&queue, |item| ran.push(item), || {});
        assert_eq!(ran, [1, 2, 3]);
        assert!(queue.is_empty());
    }

    #[test]
    fn an_item_queued_during_a_drain_waits_for_the_next_wake() {
        let queue = Queue::new();
        queue.push(1);
        let ran = RefCell::new(Vec::new());
        drain(
            &queue,
            |item| {
                ran.borrow_mut().push(item);
                assert!(queue.push(2), "the running batch left the queue empty");
            },
            || panic!("nothing was missed"),
        );
        assert_eq!(*ran.borrow(), [1]);
        drain(&queue, |item| ran.borrow_mut().push(item), || {});
        assert_eq!(*ran.borrow(), [1, 2]);
    }

    #[test]
    fn a_nested_drain_runs_nothing_and_the_outer_one_wakes_again() {
        let queue = Queue::new();
        queue.push(1);
        let ran = RefCell::new(Vec::new());
        let woken = Cell::new(false);
        drain(
            &queue,
            |item| {
                ran.borrow_mut().push(item);
                queue.push(2);
                drain(&queue, |item| ran.borrow_mut().push(item), || {});
            },
            || woken.set(true),
        );
        assert_eq!(*ran.borrow(), [1], "the nested drain ran nothing");
        assert!(woken.get(), "the item it missed gets a wake of its own");
        drain(&queue, |item| ran.borrow_mut().push(item), || {});
        assert_eq!(*ran.borrow(), [1, 2]);
    }
}
