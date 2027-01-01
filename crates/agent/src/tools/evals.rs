#[cfg(all(test, feature = "unit-eval"))]
use futures::future::LocalBoxFuture;
#[cfg(all(test, feature = "unit-eval"))]
use gpui::{TestAppContext, TestBackgroundExecutorExt as _};
#[cfg(all(test, feature = "unit-eval"))]
use std::{fmt::Display, time::Duration};

#[cfg(all(test, feature = "unit-eval"))]
mod edit_file;
#[cfg(all(test, feature = "unit-eval"))]
mod terminal_tool;
#[cfg(all(test, feature = "unit-eval"))]
mod write_file;

#[cfg(all(test, feature = "unit-eval"))]
fn completion_retry_delay(error: &anyhow::Error, retry_attempt: usize) -> Option<Duration> {
    error
        .downcast_ref::<language_model::LanguageModelCompletionError>()?
        .retry_delay(retry_attempt)
        .map(crate::jitter_retry_delay)
}

#[cfg(all(test, feature = "unit-eval"))]
fn run_gpui_eval<T>(
    eval: impl for<'a> FnOnce(&'a mut TestAppContext) -> LocalBoxFuture<'a, anyhow::Result<T>>,
    outcome: impl FnOnce(&T) -> eval_utils::OutcomeKind,
) -> eval_utils::EvalOutput<()>
where
    T: Display,
{
    let mut cx = TestAppContext::builder().with_seed(rand::random()).build();
    let entity_refcounts = cx.read(|cx| cx.ref_counts_drop_handle());
    let driver = cx.driver().clone();
    let result = driver.block_on(eval(&mut cx));
    drop(driver);

    cx.run_until_parked();
    cx.background_executor().forbid_parking();
    cx.quit();
    cx.run_until_parked();
    drop(cx);
    drop(entity_refcounts);

    match result {
        Ok(output) => eval_utils::EvalOutput {
            data: output.to_string(),
            outcome: outcome(&output),
            metadata: (),
        },
        Err(err) => eval_utils::EvalOutput {
            data: format!("{err:?}"),
            outcome: eval_utils::OutcomeKind::Error,
            metadata: (),
        },
    }
}
