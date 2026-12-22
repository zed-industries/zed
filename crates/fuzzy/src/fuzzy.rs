mod char_bag;
mod matcher;
mod paths;
mod strings;

pub use char_bag::CharBag;
pub use paths::{
    PathMatch, PathMatchCandidate, PathMatchCandidateSet, match_fixed_path_set, match_path_sets,
};
pub use strings::{StringMatch, StringMatchCandidate, match_strings, match_strings_sync};

use gpui::BackgroundExecutor;
use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

async fn match_segments<M: Ord + Send + 'static>(
    executor: BackgroundExecutor,
    count: usize,
    max_results: usize,
    cancel_flag: Arc<AtomicBool>,
    score: impl Fn(Range<usize>, &mut Vec<M>, &AtomicBool) + Send + Sync + 'static,
) -> Vec<M> {
    let score = Arc::new(score);
    let segment_size = count.div_ceil(executor.num_cpus());
    let tasks = (0..count)
        .step_by(segment_size)
        .map(|start| {
            let score = score.clone();
            let cancel_flag = cancel_flag.clone();
            let range = start..(start + segment_size).min(count);
            executor.spawn(async move {
                let mut results = Vec::with_capacity(max_results.min(range.len()));
                score(range, &mut results, &cancel_flag);
                results
            })
        })
        .collect::<Vec<_>>();
    let mut results = Vec::new();
    for task in tasks {
        results.extend(task.await);
    }
    if cancel_flag.load(Ordering::Acquire) {
        return Vec::new();
    }
    gpui_util::truncate_to_bottom_n_sorted_by(&mut results, max_results, &|a, b| b.cmp(a));
    results
}
