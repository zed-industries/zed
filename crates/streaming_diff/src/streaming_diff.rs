use ordered_float::OrderedFloat;
use std::{
    cmp,
    fmt::{self, Debug},
    ops::Range,
};

#[derive(Default)]
struct Matrix {
    cells: Vec<f64>,
    rows: usize,
    cols: usize,
}

impl Matrix {
    fn new() -> Self {
        Self {
            cells: Vec::new(),
            rows: 0,
            cols: 0,
        }
    }

    fn resize(&mut self, rows: usize, cols: usize) {
        self.cells.resize(rows * cols, 0.);
        self.rows = rows;
        self.cols = cols;
    }

    fn swap_columns(&mut self, col1: usize, col2: usize) {
        if col1 == col2 {
            return;
        }

        if col1 >= self.cols {
            panic!("column out of bounds");
        }

        if col2 >= self.cols {
            panic!("column out of bounds");
        }

        unsafe {
            let ptr = self.cells.as_mut_ptr();
            std::ptr::swap_nonoverlapping(
                ptr.add(col1 * self.rows),
                ptr.add(col2 * self.rows),
                self.rows,
            );
        }
    }

    fn get(&self, row: usize, col: usize) -> f64 {
        if row >= self.rows {
            panic!("row out of bounds")
        }

        if col >= self.cols {
            panic!("column out of bounds")
        }
        self.cells[col * self.rows + row]
    }

    fn set(&mut self, row: usize, col: usize, value: f64) {
        if row >= self.rows {
            panic!("row out of bounds")
        }

        if col >= self.cols {
            panic!("column out of bounds")
        }

        self.cells[col * self.rows + row] = value;
    }

    fn adjacent_columns_mut(&mut self, current_col: usize) -> (&[f64], &mut [f64]) {
        if current_col == 0 || current_col >= self.cols {
            panic!("column out of bounds");
        }

        let current_col_start = current_col * self.rows;
        let previous_col_start = current_col_start - self.rows;
        let (before_current, current_and_after) = self.cells.split_at_mut(current_col_start);
        (
            &before_current[previous_col_start..current_col_start],
            &mut current_and_after[..self.rows],
        )
    }
}

impl Debug for Matrix {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        writeln!(f)?;
        for i in 0..self.rows {
            for j in 0..self.cols {
                write!(f, "{:5}", self.get(i, j))?;
            }
            writeln!(f)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub enum CharOperation {
    Insert { text: String },
    Delete { bytes: usize },
    Keep { bytes: usize },
}

#[derive(Default)]
pub struct StreamingDiff {
    old: Vec<char>,
    new: Vec<char>,
    scores: Matrix,
    old_text_ix: usize,
    new_text_ix: usize,
    previous_equal_runs: Vec<u32>,
    current_equal_runs: Vec<u32>,
}

impl StreamingDiff {
    const INSERTION_SCORE: f64 = -1.;
    const DELETION_SCORE: f64 = -20.;
    const EQUALITY_BASE: f64 = 1.8;
    const MAX_EQUALITY_EXPONENT: i32 = 16;

    pub fn new(old: String) -> Self {
        let old = old.chars().collect::<Vec<_>>();
        let old_len = old.len();
        let mut scores = Matrix::new();
        scores.resize(old_len + 1, 1);
        for i in 0..=old_len {
            scores.set(i, 0, i as f64 * Self::DELETION_SCORE);
        }
        Self {
            old,
            new: Vec::new(),
            scores,
            old_text_ix: 0,
            new_text_ix: 0,
            previous_equal_runs: vec![0; old_len + 1],
            current_equal_runs: vec![0; old_len + 1],
        }
    }

    pub fn push_new(&mut self, text: &str) -> Vec<CharOperation> {
        if text.is_empty() {
            return Vec::new();
        }
        if self.old_text_ix == self.old.len() {
            return vec![CharOperation::Insert { text: text.into() }];
        }

        self.new.extend(text.chars());
        self.scores.swap_columns(0, self.scores.cols - 1);
        self.scores
            .resize(self.old.len() + 1, self.new.len() - self.new_text_ix + 1);

        for j in self.new_text_ix + 1..=self.new.len() {
            self.current_equal_runs.fill(0);
            let relative_j = j - self.new_text_ix;
            let new_char = self.new[j - 1];
            let old = &self.old;
            let previous_equal_runs = &self.previous_equal_runs;
            let current_equal_runs = &mut self.current_equal_runs;
            let (previous_scores, current_scores) = self.scores.adjacent_columns_mut(relative_j);

            current_scores[0] = j as f64 * Self::INSERTION_SCORE;
            for i in 1..=old.len() {
                let insertion_score = previous_scores[i] + Self::INSERTION_SCORE;
                let deletion_score = current_scores[i - 1] + Self::DELETION_SCORE;
                let equality_score = if old[i - 1] == new_char {
                    let equal_run = previous_equal_runs[i - 1] + 1;
                    current_equal_runs[i] = equal_run;

                    let exponent = cmp::min(equal_run as i32 / 4, Self::MAX_EQUALITY_EXPONENT);
                    previous_scores[i - 1] + Self::EQUALITY_BASE.powi(exponent)
                } else {
                    f64::NEG_INFINITY
                };

                current_scores[i] = insertion_score.max(deletion_score).max(equality_score);
            }

            std::mem::swap(&mut self.previous_equal_runs, &mut self.current_equal_runs);
        }

        let mut max_score = f64::NEG_INFINITY;
        let mut next_old_text_ix = self.old_text_ix;
        let next_new_text_ix = self.new.len();
        for i in self.old_text_ix..=self.old.len() {
            let score = self.scores.get(i, next_new_text_ix - self.new_text_ix);
            if score > max_score {
                max_score = score;
                next_old_text_ix = i;
            }
        }

        let hunks = self.backtrack(next_old_text_ix, next_new_text_ix);
        self.old_text_ix = next_old_text_ix;
        self.new_text_ix = next_new_text_ix;
        hunks
    }

    fn backtrack(&self, old_text_ix: usize, new_text_ix: usize) -> Vec<CharOperation> {
        let mut pending_insert: Option<Range<usize>> = None;
        let mut hunks = Vec::new();
        let mut i = old_text_ix;
        let mut j = new_text_ix;
        while (i, j) != (self.old_text_ix, self.new_text_ix) {
            let insertion_score = if j > self.new_text_ix {
                Some((i, j - 1))
            } else {
                None
            };
            let deletion_score = if i > self.old_text_ix {
                Some((i - 1, j))
            } else {
                None
            };
            let equality_score = if i > self.old_text_ix && j > self.new_text_ix {
                if self.old[i - 1] == self.new[j - 1] {
                    Some((i - 1, j - 1))
                } else {
                    None
                }
            } else {
                None
            };

            let (prev_i, prev_j) = [insertion_score, deletion_score, equality_score]
                .iter()
                .max_by_key(|cell| {
                    cell.map(|(i, j)| OrderedFloat(self.scores.get(i, j - self.new_text_ix)))
                })
                .unwrap()
                .unwrap();

            if prev_i == i && prev_j == j - 1 {
                if let Some(pending_insert) = pending_insert.as_mut() {
                    pending_insert.start = prev_j;
                } else {
                    pending_insert = Some(prev_j..j);
                }
            } else {
                if let Some(range) = pending_insert.take() {
                    hunks.push(CharOperation::Insert {
                        text: self.new[range].iter().collect(),
                    });
                }

                let char_len = self.old[i - 1].len_utf8();
                if prev_i == i - 1 && prev_j == j {
                    if let Some(CharOperation::Delete { bytes: len }) = hunks.last_mut() {
                        *len += char_len;
                    } else {
                        hunks.push(CharOperation::Delete { bytes: char_len })
                    }
                } else if let Some(CharOperation::Keep { bytes: len }) = hunks.last_mut() {
                    *len += char_len;
                } else {
                    hunks.push(CharOperation::Keep { bytes: char_len })
                }
            }

            i = prev_i;
            j = prev_j;
        }

        if let Some(range) = pending_insert.take() {
            hunks.push(CharOperation::Insert {
                text: self.new[range].iter().collect(),
            });
        }

        hunks.reverse();
        hunks
    }

    pub fn finish(self) -> Vec<CharOperation> {
        self.backtrack(self.old.len(), self.new.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::prelude::*;
    use std::env;

    #[test]
    fn test_insert_after_consuming_old_text() {
        let mut diff = StreamingDiff::new("a🍐".into());
        assert!(diff.push_new("").is_empty());
        let mut operations = diff.push_new("a🍐");
        let score_capacity = diff.scores.cells.capacity();
        let suffix = "\n追加".repeat(128);
        operations.extend(diff.push_new(&suffix));
        assert!(diff.push_new("").is_empty());
        assert_eq!(diff.scores.cells.capacity(), score_capacity);
        assert!(diff.finish().is_empty());
        assert_eq!(
            apply_char_operations("a🍐", &operations),
            format!("a🍐{suffix}")
        );
    }

    #[test]
    fn test_insert_into_empty_text() {
        for mut diff in [StreamingDiff::default(), StreamingDiff::new(String::new())] {
            assert!(diff.push_new("").is_empty());
            for chunk in ["🎉", "\n"] {
                assert!(matches!(
                    diff.push_new(chunk).as_slice(),
                    [CharOperation::Insert { text }] if text == chunk
                ));
            }
            assert!(diff.finish().is_empty());
        }
    }

    #[test]
    fn test_random_diffs() {
        random_test(|mut rng| {
            let old_text_len = env::var("OLD_TEXT_LEN")
                .map(|i| i.parse().expect("invalid `OLD_TEXT_LEN` variable"))
                .unwrap_or(10);

            let old = random_text(&mut rng, old_text_len);
            println!("old text: {:?}", old);

            let new = randomly_edit(&old, &mut rng);
            println!("new text: {:?}", new);

            let char_operations = random_streaming_diff(&mut rng, &old, &new);
            println!("char operations: {:?}", char_operations);

            // Use apply_char_operations to verify the result
            let patched = apply_char_operations(&old, &char_operations);
            assert_eq!(patched, new);
        });
    }

    fn random_streaming_diff(rng: &mut impl Rng, old: &str, new: &str) -> Vec<CharOperation> {
        let mut diff = StreamingDiff::new(old.to_string());
        let mut char_operations = Vec::new();
        let mut new_len = 0;

        while new_len < new.len() {
            let mut chunk_len = rng.random_range(1..=new.len() - new_len);
            while !new.is_char_boundary(new_len + chunk_len) {
                chunk_len += 1;
            }
            let chunk = &new[new_len..new_len + chunk_len];
            let new_hunks = diff.push_new(chunk);
            char_operations.extend(new_hunks);
            new_len += chunk_len;
        }

        char_operations.extend(diff.finish());
        char_operations
    }

    fn random_test<F>(mut test_fn: F)
    where
        F: FnMut(StdRng),
    {
        let iterations = env::var("ITERATIONS")
            .map(|i| i.parse().expect("invalid `ITERATIONS` variable"))
            .unwrap_or(100);

        let seed: u64 = env::var("SEED")
            .map(|s| s.parse().expect("invalid `SEED` variable"))
            .unwrap_or(0);

        println!(
            "Running test with {} iterations and seed {}",
            iterations, seed
        );

        for i in 0..iterations {
            println!("Iteration {}", i + 1);
            let rng = StdRng::seed_from_u64(seed + i);
            test_fn(rng);
        }
    }

    #[test]
    fn test_apply_char_operations() {
        let old_text = "Hello, world!";
        let char_ops = vec![
            CharOperation::Keep { bytes: 7 },
            CharOperation::Delete { bytes: 5 },
            CharOperation::Insert {
                text: "Rust".to_string(),
            },
            CharOperation::Keep { bytes: 1 },
        ];
        let result = apply_char_operations(old_text, &char_ops);
        assert_eq!(result, "Hello, Rust!");
    }

    fn random_text(rng: &mut impl Rng, length: usize) -> String {
        util::RandomCharIter::new(rng).take(length).collect()
    }

    fn randomly_edit(text: &str, rng: &mut impl Rng) -> String {
        let mut result = String::from(text);
        let edit_count = rng.random_range(1..=5);

        fn random_char_range(text: &str, rng: &mut impl Rng) -> (usize, usize) {
            let mut start = rng.random_range(0..=text.len());
            while !text.is_char_boundary(start) {
                start -= 1;
            }
            let mut end = rng.random_range(start..=text.len());
            while !text.is_char_boundary(end) {
                end += 1;
            }
            (start, end)
        }

        for _ in 0..edit_count {
            match rng.random_range(0..3) {
                0 => {
                    // Insert
                    let (pos, _) = random_char_range(&result, rng);
                    let insert_len = rng.random_range(1..=5);
                    let insert_text: String = random_text(rng, insert_len);
                    result.insert_str(pos, &insert_text);
                }
                1 => {
                    // Delete
                    if !result.is_empty() {
                        let (start, end) = random_char_range(&result, rng);
                        result.replace_range(start..end, "");
                    }
                }
                2 => {
                    // Replace
                    if !result.is_empty() {
                        let (start, end) = random_char_range(&result, rng);
                        let replace_len = end - start;
                        let replace_text: String = random_text(rng, replace_len);
                        result.replace_range(start..end, &replace_text);
                    }
                }
                _ => unreachable!(),
            }
        }

        result
    }

    fn apply_char_operations(old_text: &str, char_ops: &[CharOperation]) -> String {
        let mut result = String::new();
        let mut old_ix = 0;

        for operation in char_ops {
            match operation {
                CharOperation::Keep { bytes } => {
                    result.push_str(&old_text[old_ix..old_ix + bytes]);
                    old_ix += bytes;
                }
                CharOperation::Delete { bytes } => {
                    old_ix += bytes;
                }
                CharOperation::Insert { text } => {
                    result.push_str(text);
                }
            }
        }

        result
    }
}
