use crate::{
    CharBag,
    matcher::{MatchCandidate, Matcher, Query},
};
use gpui::BackgroundExecutor;
use std::{
    borrow::Borrow,
    cmp::Ordering,
    iter,
    ops::Range,
    sync::{
        Arc,
        atomic::{self, AtomicBool},
    },
};

#[derive(Clone, Debug)]
pub struct StringMatchCandidate {
    pub id: usize,
    pub string: String,
    pub char_bag: CharBag,
}

impl StringMatchCandidate {
    pub fn new(id: usize, string: &str) -> Self {
        Self {
            id,
            string: string.into(),
            char_bag: string.into(),
        }
    }
}

impl MatchCandidate for &StringMatchCandidate {
    fn has_chars(&self, bag: CharBag) -> bool {
        self.char_bag.is_superset(bag)
    }

    fn candidate_chars(&self) -> impl Iterator<Item = char> {
        self.string.chars()
    }
}

#[derive(Clone, Debug)]
pub struct StringMatch {
    pub candidate_id: usize,
    pub score: f64,
    pub positions: Vec<usize>,
    pub string: String,
}

impl StringMatch {
    pub fn ranges(&self) -> impl '_ + Iterator<Item = Range<usize>> {
        let mut positions = self.positions.iter().peekable();
        iter::from_fn(move || {
            if let Some(start) = positions.next().copied() {
                let Some(char_len) = self.char_len_at_index(start) else {
                    log::error!(
                        "Invariant violation: Index {start} out of range or not on a utf-8 boundary in string {:?}",
                        self.string
                    );
                    return None;
                };
                let mut end = start + char_len;
                while let Some(next_start) = positions.peek() {
                    if end == **next_start {
                        let Some(char_len) = self.char_len_at_index(end) else {
                            log::error!(
                                "Invariant violation: Index {end} out of range or not on a utf-8 boundary in string {:?}",
                                self.string
                            );
                            return None;
                        };
                        end += char_len;
                        positions.next();
                    } else {
                        break;
                    }
                }

                return Some(start..end);
            }
            None
        })
    }

    /// Gets the byte length of the utf-8 character at a byte offset. If the index is out of range
    /// or not on a utf-8 boundary then None is returned.
    fn char_len_at_index(&self, ix: usize) -> Option<usize> {
        self.string
            .get(ix..)
            .and_then(|slice| slice.chars().next().map(|char| char.len_utf8()))
    }
}

impl PartialEq for StringMatch {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for StringMatch {}

impl PartialOrd for StringMatch {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StringMatch {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .partial_cmp(&other.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| self.candidate_id.cmp(&other.candidate_id))
    }
}

pub async fn match_strings<T: Borrow<StringMatchCandidate> + Send + Sync + 'static>(
    candidates: Arc<Vec<T>>,
    query: &str,
    smart_case: bool,
    penalize_length: bool,
    max_results: usize,
    cancel_flag: Arc<AtomicBool>,
    executor: BackgroundExecutor,
) -> Vec<StringMatch> {
    if candidates.is_empty() || max_results == 0 {
        return Default::default();
    }
    if query.is_empty() {
        return empty_query_results(&candidates);
    }
    let query = Query::new(query.chars());
    crate::match_segments(
        executor,
        candidates.len(),
        max_results,
        cancel_flag,
        move |range, results, cancel_flag| {
            let mut matcher = query.matcher(smart_case, penalize_length);
            match_candidates(&mut matcher, &candidates[range], results, cancel_flag);
        },
    )
    .await
}

/// Scores borrowed candidates on the calling thread.
pub fn match_strings_sync<T: Borrow<StringMatchCandidate>>(
    candidates: &[T],
    query: &str,
    smart_case: bool,
    penalize_length: bool,
    max_results: usize,
    cancel_flag: &AtomicBool,
) -> Vec<StringMatch> {
    if candidates.is_empty() || max_results == 0 {
        return Vec::new();
    }
    if query.is_empty() {
        return empty_query_results(candidates);
    }
    let query = Query::new(query.chars());
    let mut matcher = query.matcher(smart_case, penalize_length);
    let mut results = Vec::with_capacity(max_results.min(candidates.len()));
    match_candidates(&mut matcher, candidates, &mut results, cancel_flag);
    if cancel_flag.load(atomic::Ordering::Acquire) {
        return Vec::new();
    }
    gpui_util::truncate_to_bottom_n_sorted_by(&mut results, max_results, &|a, b| b.cmp(a));
    results
}

fn empty_query_results<T: Borrow<StringMatchCandidate>>(candidates: &[T]) -> Vec<StringMatch> {
    candidates
        .iter()
        .map(|candidate| StringMatch {
            candidate_id: candidate.borrow().id,
            score: 0.,
            positions: Vec::new(),
            string: candidate.borrow().string.clone(),
        })
        .collect()
}

fn match_candidates<T: Borrow<StringMatchCandidate>>(
    matcher: &mut Matcher<'_>,
    candidates: &[T],
    results: &mut Vec<StringMatch>,
    cancel_flag: &AtomicBool,
) {
    matcher.match_candidates(
        &[],
        &[],
        candidates.iter().map(|candidate| candidate.borrow()),
        results,
        cancel_flag,
        |candidate: &&StringMatchCandidate, score, positions| StringMatch {
            candidate_id: candidate.id,
            score,
            positions: positions.clone(),
            string: candidate.string.clone(),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestBackgroundExecutorExt as _;

    #[gpui::test]
    async fn match_subsets_and_segments_agree(executor: BackgroundExecutor) {
        executor.set_num_cpus(3);
        let candidates = Arc::new(
            ["café", "cab", "CAFE", "car", "cacao", "abc", "castle"]
                .into_iter()
                .enumerate()
                .map(|(id, name)| StringMatchCandidate::new(id, name))
                .collect::<Vec<_>>(),
        );
        let borrowed = candidates.iter().collect::<Vec<_>>();
        let cancel = Arc::new(AtomicBool::new(false));
        for query in ["", "c", "Ca", "fé", "xyz"] {
            let expected = match_strings_sync(&borrowed, query, true, true, 3, &cancel);
            let actual = match_strings(
                candidates.clone(),
                query,
                true,
                true,
                3,
                cancel.clone(),
                executor.clone(),
            )
            .await;
            assert_eq!(actual, expected);
            for (actual, expected) in actual.iter().zip(expected) {
                assert_eq!(actual.positions, expected.positions);
                assert_eq!(actual.string, expected.string);
            }
        }
        cancel.store(true, atomic::Ordering::Release);
        assert!(
            match_strings(candidates, "ca", true, true, 3, cancel, executor)
                .await
                .is_empty()
        );
    }
}
