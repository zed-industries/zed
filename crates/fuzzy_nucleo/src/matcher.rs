use gpui::BackgroundExecutor;
use std::{
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{Cancelled, is_cancelled};

static MATCHERS: Mutex<Vec<nucleo::Matcher>> = Mutex::new(Vec::new());

pub const LENGTH_PENALTY: f64 = 0.01;

fn pool_cap() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8)
        .max(1)
}

pub fn get_matcher(config: nucleo::Config) -> nucleo::Matcher {
    let mut matchers = MATCHERS.lock().unwrap_or_else(|e| e.into_inner());
    match matchers.pop() {
        Some(mut matcher) => {
            matcher.config = config;
            matcher
        }
        None => nucleo::Matcher::new(config),
    }
}

pub fn return_matcher(matcher: nucleo::Matcher) {
    let mut pool = MATCHERS.lock().unwrap_or_else(|e| e.into_inner());
    if pool.len() < pool_cap() {
        pool.push(matcher);
    }
}

fn get_matchers(n: usize, config: nucleo::Config) -> Vec<nucleo::Matcher> {
    let mut matchers: Vec<_> = {
        let mut pool = MATCHERS.lock().unwrap_or_else(|e| e.into_inner());
        let available = pool.len().min(n);
        pool.drain(..available)
            .map(|mut matcher| {
                matcher.config = config.clone();
                matcher
            })
            .collect()
    };
    matchers.resize_with(n, || nucleo::Matcher::new(config.clone()));
    matchers
}

fn return_matchers(matchers: Vec<nucleo::Matcher>) {
    let cap = pool_cap();
    let mut pool = MATCHERS.lock().unwrap_or_else(|e| e.into_inner());
    let space = cap.saturating_sub(pool.len());
    pool.extend(matchers.into_iter().take(space));
}

pub(crate) async fn match_segments<M: Ord + Send + 'static>(
    executor: BackgroundExecutor,
    count: usize,
    max_results: usize,
    config: nucleo::Config,
    cancel_flag: Option<Arc<AtomicBool>>,
    score: impl Fn(
        Range<usize>,
        &mut nucleo::Matcher,
        &mut Vec<M>,
        Option<&AtomicBool>,
    ) -> Result<(), Cancelled>
    + Send
    + Sync
    + 'static,
) -> Vec<M> {
    let segments = executor.num_cpus().min(count);
    let base_size = count / segments;
    let remainder = count % segments;
    let score = Arc::new(score);
    let tasks = get_matchers(segments, config)
        .into_iter()
        .enumerate()
        .map(|(index, mut matcher)| {
            let start = index * base_size + index.min(remainder);
            let end = start + base_size + usize::from(index < remainder);
            let score = score.clone();
            let cancel_flag = cancel_flag.clone();
            executor.spawn(async move {
                let mut results = Vec::with_capacity(max_results.min(end - start));
                let outcome = score(
                    start..end,
                    &mut matcher,
                    &mut results,
                    cancel_flag.as_deref(),
                );
                (matcher, outcome.map(|()| results))
            })
        })
        .collect::<Vec<_>>();

    let mut matchers = Vec::with_capacity(segments);
    let mut results = Vec::new();
    let mut cancelled = false;
    for task in tasks {
        let (matcher, segment) = task.await;
        matchers.push(matcher);
        match segment {
            Ok(segment) => results.extend(segment),
            Err(Cancelled) => cancelled = true,
        }
    }
    return_matchers(matchers);
    if cancelled || is_cancelled(cancel_flag.as_deref(), Ordering::Acquire) {
        return Vec::new();
    }
    gpui_util::truncate_to_bottom_n_sorted_by(&mut results, max_results, &|a, b| b.cmp(a));
    results
}
