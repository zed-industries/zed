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
