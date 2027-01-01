use anyhow::Result;
use futures::{Stream, StreamExt as _};
use gpui::{BackgroundExecutor, ThreadPriority};
use util::ResultExt as _;

/// Keep the audio stream on its dedicated thread until replacement or cancellation.
pub(crate) async fn run_until_device_change<S: 'static>(
    executor: &BackgroundExecutor,
    changes: &mut (impl Stream<Item = ()> + Unpin),
    start: impl FnOnce() -> Result<S> + Send + 'static,
) {
    let task = executor.spawn_dedicated_with_priority(ThreadPriority::High, move |_| async move {
        let Some(_stream) = start().log_err() else {
            return;
        };
        std::future::pending::<()>().await;
    });
    changes.next().await;
    drop(task);
}

#[cfg(test)]
#[gpui::test]
fn device_change_and_owner_drop_release_streams(cx: &mut gpui::TestAppContext) {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let (change, mut changes) = futures::channel::mpsc::unbounded();
    let first = Arc::new(AtomicBool::new(false));
    let second = Arc::new(AtomicBool::new(false));
    let streams = [first.clone(), second.clone()];
    let executor = cx.executor();
    let owner = cx.executor().spawn(async move {
        for active in streams {
            run_until_device_change(&executor, &mut changes, move || {
                active.store(true, Ordering::SeqCst);
                Ok(util::defer(move || active.store(false, Ordering::SeqCst)))
            })
            .await;
        }
    });
    cx.run_until_parked();
    assert!(first.load(Ordering::SeqCst));
    assert!(!second.load(Ordering::SeqCst));
    change.unbounded_send(()).expect("device listener active");
    cx.run_until_parked();
    assert!(!first.load(Ordering::SeqCst));
    assert!(second.load(Ordering::SeqCst));
    drop(owner);
    cx.run_until_parked();
    assert!(!second.load(Ordering::SeqCst));
}
