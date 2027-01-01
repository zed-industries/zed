use crate::{CharClassifier, CharKind, CharScopeContext, LanguageScope};
use anyhow::{Context, anyhow};
use imara_diff::{Algorithm, Diff, Hunk, InternedInput, Interner, Token, sources::lines};
use settings::WhitespaceDiffMode;
use std::{fmt::Write, iter, ops::Range, sync::Arc};

pub const HORIZONTAL_WHITESPACE: [char; 2] = [' ', '\t'];

pub fn is_horizontal_whitespace(character: char) -> bool {
    matches!(character, ' ' | '\t')
}

const MAX_WORD_DIFF_LEN: usize = 512;
const MAX_WORD_DIFF_LINE_COUNT: usize = 8;

/// Computes a diff between two strings, returning a unified diff string.
pub fn unified_diff(old_text: &str, new_text: &str) -> String {
    unified_diff_with_offsets(old_text, new_text, 0, 0)
}

/// Computes a diff between two strings, returning a unified diff string with
/// hunk headers adjusted to reflect the given starting line numbers (zero-indexed).
pub fn unified_diff_with_offsets(
    old_text: &str,
    new_text: &str,
    old_start_line: u32,
    new_start_line: u32,
) -> String {
    unified_diff_with_context(old_text, new_text, old_start_line, new_start_line, 3)
}

/// Computes a diff between two strings, returning a unified diff string with
/// hunk headers adjusted to reflect the given starting line numbers (zero-indexed),
/// and a configurable number of context lines around changes.
pub fn unified_diff_with_context(
    old_text: &str,
    new_text: &str,
    old_start_line: u32,
    new_start_line: u32,
    context_lines: u32,
) -> String {
    // The builder appends its own line terminators, so tokenize without them.
    let mut input = InternedInput::default();
    input.update_before(old_text.lines());
    input.update_after(new_text.lines());
    let diff = Diff::compute(Algorithm::Histogram, &input);
    let mut builder =
        OffsetUnifiedDiffBuilder::new(&input, old_start_line, new_start_line, context_lines);
    for hunk in diff.hunks() {
        builder.process_change(hunk.before, hunk.after);
    }
    builder.finish()
}

/// A unified diff builder that applies line number offsets to hunk headers.
struct OffsetUnifiedDiffBuilder<'a> {
    before: &'a [Token],
    after: &'a [Token],
    interner: &'a Interner<&'a str>,

    pos: u32,
    before_hunk_start: u32,
    after_hunk_start: u32,
    before_hunk_len: u32,
    after_hunk_len: u32,

    old_line_offset: u32,
    new_line_offset: u32,
    context_lines: u32,

    buffer: String,
    dst: String,
}

impl<'a> OffsetUnifiedDiffBuilder<'a> {
    fn new(
        input: &'a InternedInput<&'a str>,
        old_line_offset: u32,
        new_line_offset: u32,
        context_lines: u32,
    ) -> Self {
        Self {
            before_hunk_start: 0,
            after_hunk_start: 0,
            before_hunk_len: 0,
            after_hunk_len: 0,
            old_line_offset,
            new_line_offset,
            context_lines,
            buffer: String::with_capacity(8),
            dst: String::new(),
            interner: &input.interner,
            before: &input.before,
            after: &input.after,
            pos: 0,
        }
    }

    fn print_tokens(&mut self, tokens: &[Token], prefix: char) {
        for &token in tokens {
            writeln!(&mut self.buffer, "{prefix}{}", self.interner[token]).unwrap();
        }
    }

    fn flush(&mut self) {
        if self.before_hunk_len == 0 && self.after_hunk_len == 0 {
            return;
        }

        let end = (self.pos + self.context_lines).min(self.before.len() as u32);
        self.update_pos(end, end);

        writeln!(
            &mut self.dst,
            "@@ -{},{} +{},{} @@",
            self.before_hunk_start + 1 + self.old_line_offset,
            self.before_hunk_len,
            self.after_hunk_start + 1 + self.new_line_offset,
            self.after_hunk_len,
        )
        .unwrap();
        write!(&mut self.dst, "{}", self.buffer).unwrap();
        self.buffer.clear();
        self.before_hunk_len = 0;
        self.after_hunk_len = 0;
    }

    fn update_pos(&mut self, print_to: u32, move_to: u32) {
        self.print_tokens(&self.before[self.pos as usize..print_to as usize], ' ');
        let len = print_to - self.pos;
        self.pos = move_to;
        self.before_hunk_len += len;
        self.after_hunk_len += len;
    }
}

impl OffsetUnifiedDiffBuilder<'_> {
    fn process_change(&mut self, before: Range<u32>, after: Range<u32>) {
        if before.start - self.pos > self.context_lines * 2 {
            self.flush();
        }
        if self.before_hunk_len == 0 && self.after_hunk_len == 0 {
            self.pos = before.start.saturating_sub(self.context_lines);
            self.before_hunk_start = self.pos;
            self.after_hunk_start = after.start.saturating_sub(self.context_lines);
        }
        self.update_pos(before.start, before.end);
        self.before_hunk_len += before.end - before.start;
        self.after_hunk_len += after.end - after.start;
        self.print_tokens(
            &self.before[before.start as usize..before.end as usize],
            '-',
        );
        self.print_tokens(&self.after[after.start as usize..after.end as usize], '+');
    }

    fn finish(mut self) -> String {
        self.flush();
        self.dst
    }
}

/// Computes a diff between two strings, returning a vector of old and new row
/// ranges.
pub fn line_diff(old_text: &str, new_text: &str) -> Vec<(Range<u32>, Range<u32>)> {
    let mut edits = Vec::new();
    let input = InternedInput::new(lines(old_text), lines(new_text));
    diff_internal(&input, &mut |_, _, old_rows, new_rows| {
        edits.push((old_rows, new_rows));
    });
    edits
}

/// Computes a diff between two strings, returning a vector of edits.
///
/// The edits are represented as tuples of byte ranges and replacement strings.
///
/// Internally, this function first performs a line-based diff, and then performs a second
/// word-based diff within hunks that replace small numbers of lines.
pub fn text_diff(old_text: &str, new_text: &str) -> Vec<(Range<usize>, Arc<str>)> {
    text_diff_with_options(old_text, new_text, DiffOptions::default())
}

/// Computes word-level diff ranges between two strings.
///
/// Returns a tuple of (old_ranges, new_ranges) where each vector contains
/// the byte ranges of changed words in the respective text.
pub fn word_diff_ranges(
    old_text: &str,
    new_text: &str,
    options: DiffOptions,
) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    if options.whitespace_diff_mode == WhitespaceDiffMode::None {
        let mut input: InternedInput<&str> = InternedInput::default();
        input.update_before(tokenize(old_text, options.language_scope.clone()));
        input.update_after(tokenize(new_text, options.language_scope));

        let mut old_ranges: Vec<Range<usize>> = Vec::new();
        let mut new_ranges: Vec<Range<usize>> = Vec::new();

        diff_internal(&input, &mut |old_byte_range, new_byte_range, _, _| {
            if !old_byte_range.is_empty() {
                if let Some(last) = old_ranges.last_mut()
                    && last.end >= old_byte_range.start
                {
                    last.end = old_byte_range.end;
                } else {
                    old_ranges.push(old_byte_range);
                }
            }

            if !new_byte_range.is_empty() {
                if let Some(last) = new_ranges.last_mut()
                    && last.end >= new_byte_range.start
                {
                    last.end = new_byte_range.end;
                } else {
                    new_ranges.push(new_byte_range);
                }
            }
        });

        return (old_ranges, new_ranges);
    }

    let old_tokens = collect_filtered_tokens(
        old_text,
        options.whitespace_diff_mode,
        options.language_scope.clone(),
    );
    let new_tokens = collect_filtered_tokens(
        new_text,
        options.whitespace_diff_mode,
        options.language_scope,
    );

    let mut input: InternedInput<&str> = InternedInput::default();
    input.update_before(old_tokens.iter().map(|(token, _)| *token));
    input.update_after(new_tokens.iter().map(|(token, _)| *token));

    let diff = Diff::compute(Algorithm::Histogram, &input);
    let mut hunks: Vec<Hunk> = diff.hunks().collect();
    if options.whitespace_diff_mode == WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines {
        move_token_hunks_to_whole_lines(&mut hunks, old_text, &old_tokens, new_text, &new_tokens);
    }
    let mut old_ranges = Vec::new();
    let mut new_ranges = Vec::new();

    for hunk in hunks {
        push_token_byte_ranges(
            &old_tokens[hunk.before.start as usize..hunk.before.end as usize],
            &mut old_ranges,
        );
        push_token_byte_ranges(
            &new_tokens[hunk.after.start as usize..hunk.after.end as usize],
            &mut new_ranges,
        );
    }

    (old_ranges, new_ranges)
}

fn collect_filtered_tokens(
    text: &str,
    mode: WhitespaceDiffMode,
    language_scope: Option<LanguageScope>,
) -> Vec<(&str, Range<usize>)> {
    match mode {
        WhitespaceDiffMode::None => tokenize_with_newlines(text, language_scope).collect(),
        WhitespaceDiffMode::TrimWhitespace => {
            let mut tokens = Vec::new();
            let mut iterator = tokenize_with_newlines(text, language_scope).peekable();
            let mut at_line_start = true;
            while let Some((token, range)) = iterator.next() {
                if token == "\n" {
                    tokens.push((token, range));
                    at_line_start = true;
                    continue;
                }
                let is_horizontal = token.chars().all(is_horizontal_whitespace);
                let at_line_end = iterator
                    .peek()
                    .is_none_or(|(next_token, _)| *next_token == "\n");
                if !(is_horizontal && (at_line_start || at_line_end)) {
                    tokens.push((token, range));
                }
                at_line_start = false;
            }
            tokens
        }
        WhitespaceDiffMode::IgnoreWhitespace => ignore_whitespace_tokens(text, language_scope),
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines => {
            ignore_whitespace_and_empty_lines_tokens(text, language_scope)
        }
    }
}

fn push_token_byte_ranges(tokens: &[(&str, Range<usize>)], target: &mut Vec<Range<usize>>) {
    for (_, range) in tokens {
        if range.is_empty() {
            continue;
        }
        if let Some(last) = target.last_mut()
            && last.end == range.start
        {
            last.end = range.end;
        } else {
            target.push(range.clone());
        }
    }
}

/// Computes character-level diff between two strings.
///
/// Usually, you should use `text_diff`, which performs a word-wise diff.
pub fn char_diff<'a>(old_text: &'a str, new_text: &'a str) -> Vec<(Range<usize>, &'a str)> {
    let mut input: InternedInput<&str> = InternedInput::default();
    input.update_before(tokenize_chars(old_text));
    input.update_after(tokenize_chars(new_text));
    let mut edits: Vec<(Range<usize>, &str)> = Vec::new();
    diff_internal(&input, &mut |old_byte_range, new_byte_range, _, _| {
        let replacement = if new_byte_range.is_empty() {
            ""
        } else {
            &new_text[new_byte_range]
        };
        edits.push((old_byte_range, replacement));
    });
    edits
}

pub struct DiffOptions {
    pub language_scope: Option<LanguageScope>,
    pub max_word_diff_len: usize,
    pub max_word_diff_line_count: usize,
    pub whitespace_diff_mode: WhitespaceDiffMode,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            language_scope: Default::default(),
            max_word_diff_len: MAX_WORD_DIFF_LEN,
            max_word_diff_line_count: MAX_WORD_DIFF_LINE_COUNT,
            whitespace_diff_mode: WhitespaceDiffMode::None,
        }
    }
}

/// Computes a diff between two strings, using a specific language scope's
/// word characters for word-level diffing.
pub fn text_diff_with_options(
    old_text: &str,
    new_text: &str,
    options: DiffOptions,
) -> Vec<(Range<usize>, Arc<str>)> {
    let empty: Arc<str> = Arc::default();
    let mut edits = Vec::new();
    let mut hunk_input = InternedInput::default();
    let input = InternedInput::new(lines(old_text), lines(new_text));
    diff_internal(&input, &mut |old_byte_range,
                                new_byte_range,
                                old_rows,
                                new_rows| {
        if should_perform_word_diff_within_hunk(
            &old_rows,
            &old_byte_range,
            &new_rows,
            &new_byte_range,
            &options,
        ) {
            let old_offset = old_byte_range.start;
            let new_offset = new_byte_range.start;
            hunk_input.clear();
            hunk_input.update_before(tokenize(
                &old_text[old_byte_range],
                options.language_scope.clone(),
            ));
            hunk_input.update_after(tokenize(
                &new_text[new_byte_range],
                options.language_scope.clone(),
            ));
            diff_internal(&hunk_input, &mut |old_byte_range, new_byte_range, _, _| {
                let old_byte_range =
                    old_offset + old_byte_range.start..old_offset + old_byte_range.end;
                let new_byte_range =
                    new_offset + new_byte_range.start..new_offset + new_byte_range.end;
                let replacement_text = if new_byte_range.is_empty() {
                    empty.clone()
                } else {
                    new_text[new_byte_range].into()
                };
                edits.push((old_byte_range, replacement_text));
            });
        } else {
            let replacement_text = if new_byte_range.is_empty() {
                empty.clone()
            } else {
                new_text[new_byte_range].into()
            };
            edits.push((old_byte_range, replacement_text));
        }
    });
    edits
}

pub fn apply_diff_patch(base_text: &str, patch: &str) -> Result<String, anyhow::Error> {
    let patch = diffy::Patch::from_str(patch).context("Failed to parse patch")?;
    let result = diffy::apply(base_text, &patch);
    result.map_err(|err| anyhow!(err))
}

pub fn apply_reversed_diff_patch(base_text: &str, patch: &str) -> Result<String, anyhow::Error> {
    let patch = diffy::Patch::from_str(patch).context("Failed to parse patch")?;
    let reversed = patch.reverse();
    diffy::apply(base_text, &reversed).map_err(|err| anyhow!(err))
}

fn should_perform_word_diff_within_hunk(
    old_row_range: &Range<u32>,
    old_byte_range: &Range<usize>,
    new_row_range: &Range<u32>,
    new_byte_range: &Range<usize>,
    options: &DiffOptions,
) -> bool {
    !old_byte_range.is_empty()
        && !new_byte_range.is_empty()
        && old_byte_range.len() <= options.max_word_diff_len
        && new_byte_range.len() <= options.max_word_diff_len
        && old_row_range.len() <= options.max_word_diff_line_count
        && new_row_range.len() <= options.max_word_diff_line_count
}

fn diff_internal(
    input: &InternedInput<&str>,
    on_change: &mut dyn FnMut(Range<usize>, Range<usize>, Range<u32>, Range<u32>),
) {
    let mut old_offset = 0;
    let mut new_offset = 0;
    let mut old_token_ix = 0;
    let mut new_token_ix = 0;
    let diff = Diff::compute(Algorithm::Histogram, input);
    for hunk in diff.hunks() {
        let old_tokens = hunk.before;
        let new_tokens = hunk.after;
        old_offset += token_len(
            input,
            &input.before[old_token_ix as usize..old_tokens.start as usize],
        );
        new_offset += token_len(
            input,
            &input.after[new_token_ix as usize..new_tokens.start as usize],
        );
        let old_len = token_len(
            input,
            &input.before[old_tokens.start as usize..old_tokens.end as usize],
        );
        let new_len = token_len(
            input,
            &input.after[new_tokens.start as usize..new_tokens.end as usize],
        );
        let old_byte_range = old_offset..old_offset + old_len;
        let new_byte_range = new_offset..new_offset + new_len;
        old_token_ix = old_tokens.end;
        new_token_ix = new_tokens.end;
        old_offset = old_byte_range.end;
        new_offset = new_byte_range.end;
        on_change(old_byte_range, new_byte_range, old_tokens, new_tokens);
    }
}

fn tokenize_chars(text: &str) -> impl Iterator<Item = &str> {
    let mut chars = text.char_indices();
    iter::from_fn(move || {
        let (start, c) = chars.next()?;
        Some(&text[start..start + c.len_utf8()])
    })
}

fn tokenize(text: &str, language_scope: Option<LanguageScope>) -> impl Iterator<Item = &str> {
    tokenize_internal(text, language_scope, false).map(|(token, _)| token)
}

pub fn tokenize_with_newlines(
    text: &str,
    language_scope: Option<LanguageScope>,
) -> impl Iterator<Item = (&str, Range<usize>)> {
    tokenize_internal(text, language_scope, true)
}

/// The pieces of `text` that an ignore-whitespace comparison keeps. A space or a tab is formatting
/// and is dropped, but any other character is content and keeps its own byte span - including a
/// whitespace character such as a non-breaking space, which a reader sees as a character rather
/// than as layout. The tokenizer returns a run of repeated punctuation, or of whitespace, as one
/// token, so every character outside a word is its own piece. Keeping such a run whole would make
/// a space added inside it, as in `foo( bar() )` or between two non-breaking spaces, read as a
/// change, and dropping a whitespace run whole would hide a non-breaking space itself.
pub fn ignore_whitespace_tokens(
    text: &str,
    language_scope: Option<LanguageScope>,
) -> Vec<(&str, Range<usize>)> {
    let classifier = CharClassifier::new(language_scope.clone())
        .scope_context(Some(CharScopeContext::Completion));
    let mut tokens = Vec::new();
    for (token, range) in tokenize_with_newlines(text, language_scope) {
        if token
            .chars()
            .next()
            .is_some_and(|character| classifier.kind(character) == CharKind::Word)
        {
            tokens.push((token, range));
            continue;
        }
        for (offset, character) in token.char_indices() {
            if !is_horizontal_whitespace(character) {
                let piece_start = range.start + offset;
                let piece_end = piece_start + character.len_utf8();
                tokens.push((&text[piece_start..piece_end], piece_start..piece_end));
            }
        }
    }
    tokens
}

/// The pieces of `text` that a comparison ignoring whitespace and empty lines keeps: those of
/// `ignore_whitespace_tokens` without the line breaks, so a blank line, or a line wrapped or joined
/// at a space, is no change. A non-breaking space stays content, as it does under `git diff -w`.
pub fn ignore_whitespace_and_empty_lines_tokens(
    text: &str,
    language_scope: Option<LanguageScope>,
) -> Vec<(&str, Range<usize>)> {
    let mut tokens = ignore_whitespace_tokens(text, language_scope);
    tokens.retain(|(token, _)| *token != "\n");
    tokens
}

/// Moves each hunk that only adds or only removes tokens to an equal position nearby that lies
/// between two lines of the new text, if it has one. The tokens of
/// `ignore_whitespace_and_empty_lines_tokens` carry no line breaks, so a diff of them cannot tell
/// such positions apart: a line removed above another that opens with the same token can be removed
/// from either of the two, and the later one leaves the line's own first token behind and takes the
/// next line's instead.
pub fn move_token_hunks_to_whole_lines(
    hunks: &mut [Hunk],
    old_text: &str,
    old_tokens: &[(&str, Range<usize>)],
    new_text: &str,
    new_tokens: &[(&str, Range<usize>)],
) {
    let old = TokenizedText {
        text: old_text,
        tokens: old_tokens,
    };
    let new = TokenizedText {
        text: new_text,
        tokens: new_tokens,
    };
    let (mut previous_old_end, mut previous_new_end) = (0, 0);
    for index in 0..hunks.len() {
        let (next_old_start, next_new_start) = hunks
            .get(index + 1)
            .map_or((old_tokens.len() as u32, new_tokens.len() as u32), |next| {
                (next.before.start, next.after.start)
            });
        let Some(hunk) = hunks.get_mut(index) else {
            break;
        };
        if hunk.after.is_empty() {
            let bounds = previous_old_end..next_old_start;
            let start = old.whole_line_start(&hunk.before, bounds, &new, &hunk.after);
            hunk.after = shifted(&hunk.after, hunk.before.start, start);
            hunk.before = shifted(&hunk.before, hunk.before.start, start);
        } else if hunk.before.is_empty() {
            let bounds = previous_new_end..next_new_start;
            let start = new.whole_line_start(&hunk.after, bounds, &new, &hunk.after);
            hunk.before = shifted(&hunk.before, hunk.after.start, start);
            hunk.after = shifted(&hunk.after, hunk.after.start, start);
        }
        previous_old_end = hunk.before.end;
        previous_new_end = hunk.after.end;
    }
}

fn shifted(range: &Range<u32>, from: u32, to: u32) -> Range<u32> {
    range.start + to - from..range.end + to - from
}

struct TokenizedText<'a> {
    text: &'a str,
    tokens: &'a [(&'a str, Range<usize>)],
}

impl TokenizedText<'_> {
    /// Where the change that holds `tokens` of this text starts once it lies between two lines of
    /// `new`, or where it starts now if no position does. It can move within `bounds` as long as it
    /// drops a token at one end and takes an equal one at the other. `new_tokens` is the change's
    /// range in `new`, which is empty where the change removes tokens.
    ///
    /// The staged status of a hunk compares where two diffs of one buffer, `new`, put a change.
    /// Their old texts can space and wrap the same tokens differently, so only `new` decides which
    /// positions fit and which of them is best. Removed tokens can therefore still share a line of
    /// the old text with tokens that stay. The diffs can also hold more or fewer tokens in the
    /// change, so only positions that still cover the first token of the last position count: lines
    /// added to the buffer overlap at any two of them.
    ///
    /// Of these positions this takes the one before the least indented line, then one below an
    /// empty line, then the last. Added lines that are whole at the last position only trade a line
    /// for an equal one with the same indent, so that an unchanged line keeps its own. Removed
    /// tokens that end in a bracket they leave open at the last of these positions take that one,
    /// as `"a": {` removed below a line `{` only ends like that line.
    fn whole_line_start(
        &self,
        tokens: &Range<u32>,
        bounds: Range<u32>,
        new: &TokenizedText,
        new_tokens: &Range<u32>,
    ) -> u32 {
        let token_count = tokens.end - tokens.start;
        let new_tokens_at = |start: u32| shifted(new_tokens, tokens.start, start);
        let fits = |start: u32| {
            let new_tokens = new_tokens_at(start);
            new.is_between_lines(new_tokens.start) && new.is_between_lines(new_tokens.end)
        };

        let mut last_start = tokens.start;
        while last_start + token_count < bounds.end
            && self.is_same_token(last_start, last_start + token_count)
        {
            last_start += 1;
        }
        let adds_whole_lines = !new_tokens.is_empty() && fits(last_start);
        let mut first_start = last_start;
        while first_start > bounds.start
            && last_start - first_start + 1 < token_count
            && self.is_same_token(first_start - 1, first_start + token_count - 1)
            && (!adds_whole_lines
                || self.is_indented_alike(first_start - 1, first_start + token_count - 1))
        {
            first_start -= 1;
        }

        let mut fitting_starts = (first_start..=last_start)
            .rev()
            .filter(|start| fits(*start))
            .peekable();
        if let Some(&last_fitting_start) = fitting_starts.peek()
            && new_tokens.is_empty()
            && self.ends_in_open_bracket(last_fitting_start..last_fitting_start + token_count)
        {
            return last_fitting_start;
        }
        fitting_starts
            .min_by_key(|start| {
                let index = new_tokens_at(*start).start;
                let is_below_empty_line = new.text[new.gap_before(index)].matches('\n').count() > 1;
                (new.indent_before(index).len(), !is_below_empty_line)
            })
            .unwrap_or(tokens.start)
    }

    fn is_same_token(&self, first: u32, second: u32) -> bool {
        let text = |index: u32| self.tokens.get(index as usize).map(|(text, _)| *text);
        text(first) == text(second)
    }

    /// Whether both tokens start a line with the same indent, or both follow the same spaces.
    fn is_indented_alike(&self, first: u32, second: u32) -> bool {
        self.is_between_lines(first) == self.is_between_lines(second)
            && self.indent_before(first) == self.indent_before(second)
    }

    /// Whether the last of `tokens` is an opening bracket and they open more than they close.
    fn ends_in_open_bracket(&self, tokens: Range<u32>) -> bool {
        let Some(tokens) = self.tokens.get(tokens.start as usize..tokens.end as usize) else {
            return false;
        };
        let (opening, closing) = (["(", "[", "{"], [")", "]", "}"]);
        let count = |brackets: [&str; 3]| {
            let is_bracket = |(text, _): &&(&str, Range<usize>)| brackets.contains(text);
            tokens.iter().filter(is_bracket).count()
        };
        tokens
            .last()
            .is_some_and(|(text, _)| opening.contains(text))
            && count(opening) > count(closing)
    }

    fn is_between_lines(&self, index: u32) -> bool {
        index == 0
            || index as usize >= self.tokens.len()
            || self.text[self.gap_before(index)].contains('\n')
    }

    /// The part of `gap_before` that is on the same line as the token at `index`, or nothing at the
    /// end of the text, where spaces can follow the last line break.
    fn indent_before(&self, index: u32) -> &str {
        if index as usize >= self.tokens.len() {
            return "";
        }
        let gap = &self.text[self.gap_before(index)];
        gap.rsplit_once('\n').map_or(gap, |(_, indent)| indent)
    }

    /// The bytes between the token at `index` and the one before it.
    fn gap_before(&self, index: u32) -> Range<usize> {
        let index = index as usize;
        let start = index
            .checked_sub(1)
            .and_then(|previous| self.tokens.get(previous))
            .map_or(0, |(_, range)| range.end);
        let end = self
            .tokens
            .get(index)
            .map_or(self.text.len(), |(_, range)| range.start);
        start..end
    }
}

fn tokenize_internal(
    text: &str,
    language_scope: Option<LanguageScope>,
    split_newlines: bool,
) -> impl Iterator<Item = (&str, Range<usize>)> {
    let classifier =
        CharClassifier::new(language_scope).scope_context(Some(CharScopeContext::Completion));
    let mut chars = text.char_indices();
    let mut prev = None;
    let mut start_ix = 0;
    iter::from_fn(move || {
        for (ix, character) in chars.by_ref() {
            let mut token = None;
            let kind = classifier.kind(character);
            if let Some((prev_char, prev_kind)) = prev
                && (kind != prev_kind
                    || (kind == CharKind::Punctuation && character != prev_char)
                    || (split_newlines && (character == '\n' || prev_char == '\n')))
            {
                token = Some((&text[start_ix..ix], start_ix..ix));
                start_ix = ix;
            }
            prev = Some((character, kind));
            if token.is_some() {
                return token;
            }
        }
        if start_ix < text.len() {
            let token = (&text[start_ix..], start_ix..text.len());
            start_ix = text.len();
            return Some(token);
        }
        None
    })
}

fn token_len(input: &InternedInput<&str>, tokens: &[Token]) -> usize {
    tokens
        .iter()
        .map(|token| input.interner[*token].len())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tokenize() {
        let text = "";
        assert_eq!(tokenize(text, None).collect::<Vec<_>>(), Vec::<&str>::new());

        let text = " ";
        assert_eq!(tokenize(text, None).collect::<Vec<_>>(), vec![" "]);

        let text = "one";
        assert_eq!(tokenize(text, None).collect::<Vec<_>>(), vec!["one"]);

        let text = "one\n";
        assert_eq!(tokenize(text, None).collect::<Vec<_>>(), vec!["one", "\n"]);

        let text = "one.two(three)";
        assert_eq!(
            tokenize(text, None).collect::<Vec<_>>(),
            vec!["one", ".", "two", "(", "three", ")"]
        );

        let text = "one two three()";
        assert_eq!(
            tokenize(text, None).collect::<Vec<_>>(),
            vec!["one", " ", "two", " ", "three", "(", ")"]
        );

        let text = "   one\n two three";
        assert_eq!(
            tokenize(text, None).collect::<Vec<_>>(),
            vec!["   ", "one", "\n ", "two", " ", "three"]
        );
    }

    #[test]
    fn test_text_diff() {
        let old_text = "one two three";
        let new_text = "one TWO three";
        assert_eq!(text_diff(old_text, new_text), [(4..7, "TWO".into()),]);

        let old_text = "one\ntwo\nthree\n";
        let new_text = "one\ntwo\nAND\nTHEN\nthree\n";
        assert_eq!(
            text_diff(old_text, new_text),
            [(8..8, "AND\nTHEN\n".into()),]
        );

        let old_text = "one two\nthree four five\nsix seven eight nine\nten\n";
        let new_text = "one two\nthree FOUR five\nsix SEVEN eight nine\nten\nELEVEN\n";
        assert_eq!(
            text_diff(old_text, new_text),
            [
                (14..18, "FOUR".into()),
                (28..33, "SEVEN".into()),
                (49..49, "ELEVEN\n".into())
            ]
        );
    }

    #[test]
    fn test_apply_diff_patch() {
        let old_text = "one two\nthree four five\nsix seven eight nine\nten\n";
        let new_text = "one two\nthree FOUR five\nsix SEVEN eight nine\nten\nELEVEN\n";
        let patch = unified_diff(old_text, new_text);
        assert_eq!(apply_diff_patch(old_text, &patch).unwrap(), new_text);
    }

    #[test]
    fn test_apply_reversed_diff_patch() {
        let old_text = "one two\nthree four five\nsix seven eight nine\nten\n";
        let new_text = "one two\nthree FOUR five\nsix SEVEN eight nine\nten\nELEVEN\n";
        let patch = unified_diff(old_text, new_text);
        assert_eq!(
            apply_reversed_diff_patch(new_text, &patch).unwrap(),
            old_text
        );
    }

    #[test]
    fn test_char_diff() {
        assert_eq!(char_diff("", ""), vec![]);
        assert_eq!(char_diff("", "abc"), vec![(0..0, "abc")]);
        assert_eq!(char_diff("abc", ""), vec![(0..3, "")]);
        assert_eq!(char_diff("ac", "abc"), vec![(1..1, "b")]); // "b" inserted
        assert_eq!(char_diff("abc", "ac"), vec![(1..2, "")]); // "b" deleted
        assert_eq!(char_diff("abc", "adc"), vec![(1..2, "d")]); // "b" replaced with "d"
        assert_eq!(char_diff("日", "日本語"), vec![(3..3, "本語")]); // "本語" inserted
        assert_eq!(char_diff("日本語", "日"), vec![(3..9, "")]); // "本語" deleted
        assert_eq!(char_diff("🎉", "🎉🎊🎈"), vec![(4..4, "🎊🎈")]); // "🎊🎈" inserted
        assert_eq!(
            char_diff("test日本", "test日本語です"),
            vec![(10..10, "語です")]
        );
    }

    #[test]
    fn test_unified_diff_with_offsets() {
        let old_text = "foo\nbar\nbaz\n";
        let new_text = "foo\nBAR\nbaz\n";

        let expected_diff_body = " foo\n-bar\n+BAR\n baz\n";

        let diff_no_offset = unified_diff(old_text, new_text);
        assert_eq!(
            diff_no_offset,
            format!("@@ -1,3 +1,3 @@\n{}", expected_diff_body)
        );

        let diff_with_offset = unified_diff_with_offsets(old_text, new_text, 9, 11);
        assert_eq!(
            diff_with_offset,
            format!("@@ -10,3 +12,3 @@\n{}", expected_diff_body)
        );

        let diff_with_offset = unified_diff_with_offsets(old_text, new_text, 99, 104);
        assert_eq!(
            diff_with_offset,
            format!("@@ -100,3 +105,3 @@\n{}", expected_diff_body)
        );
    }

    #[test]
    fn test_unified_diff_with_context() {
        // Test that full context includes all lines from the start
        let old_text = "line1\nline2\nline3\nline4\nline5\nCHANGE_ME\nline7\nline8\n";
        let new_text = "line1\nline2\nline3\nline4\nline5\nCHANGED\nline7\nline8\n";

        // With default 3 lines of context, the diff starts at line 3
        let diff_default = unified_diff_with_offsets(old_text, new_text, 0, 0);
        assert_eq!(
            diff_default,
            "@@ -3,6 +3,6 @@\n line3\n line4\n line5\n-CHANGE_ME\n+CHANGED\n line7\n line8\n"
        );

        // With full context (8 lines), the diff starts at line 1
        let diff_full_context = unified_diff_with_context(old_text, new_text, 0, 0, 8);
        assert_eq!(
            diff_full_context,
            "@@ -1,8 +1,8 @@\n line1\n line2\n line3\n line4\n line5\n-CHANGE_ME\n+CHANGED\n line7\n line8\n"
        );

        // With 0 context, only the changed line is shown
        let diff_no_context = unified_diff_with_context(old_text, new_text, 0, 0, 0);
        assert_eq!(diff_no_context, "@@ -6,1 +6,1 @@\n-CHANGE_ME\n+CHANGED\n");
    }

    #[test]
    fn test_tokenize_with_newlines_and_ignore_whitespace_and_empty_lines_tokens() {
        let text = "   one\n two  \n";
        assert_eq!(
            tokenize_with_newlines(text, None).collect::<Vec<_>>(),
            vec![
                ("   ", 0..3),
                ("one", 3..6),
                ("\n", 6..7),
                (" ", 7..8),
                ("two", 8..11),
                ("  ", 11..13),
                ("\n", 13..14),
            ]
        );
        assert_eq!(
            ignore_whitespace_and_empty_lines_tokens(text, None),
            vec![("one", 3..6), ("two", 8..11)]
        );
    }

    /// HEAD and the index can hold the same tokens, spaced or wrapped differently. The diffs
    /// against both then have to put a change at the same tokens of the worktree, since its staged
    /// status compares the two.
    #[test]
    fn test_move_token_hunks_to_whole_lines_to_the_same_place_for_any_old_spacing() {
        let moved_hunks = |old_text: &str, new_text: &str| -> Vec<(Range<u32>, Range<u32>)> {
            let old_tokens = ignore_whitespace_and_empty_lines_tokens(old_text, None);
            let new_tokens = ignore_whitespace_and_empty_lines_tokens(new_text, None);
            let mut input = InternedInput::default();
            input.update_before(old_tokens.iter().map(|(text, _)| *text));
            input.update_after(new_tokens.iter().map(|(text, _)| *text));
            let mut diff = Diff::compute(Algorithm::Histogram, &input);
            diff.postprocess_no_heuristic(&input);
            let mut hunks: Vec<Hunk> = diff.hunks().collect();
            move_token_hunks_to_whole_lines(
                &mut hunks,
                old_text,
                &old_tokens,
                new_text,
                &new_tokens,
            );
            hunks
                .into_iter()
                .map(|hunk| (hunk.before, hunk.after))
                .collect()
        };

        for (old_texts, new_text, expected) in [
            // `q r p` is removed above `q s`, wherever the old text indents one of the two `p`s.
            (
                ["  p\nq\nr\np\nq s\n", "p\nq\nr\n  p\nq s\n"],
                "p\nq s\n",
                (1..4, 1..1),
            ),
            // The place is the same although the first old text has a token that stays on the line
            // of the removed ones, which then widens the hunk's rows to that line.
            (["x y x\nz\n", "x y\nx z\n"], "x z\n", (0..2, 0..0)),
            (
                ["p\nq s\n", "  p q\ns\n"],
                "p\nq\nr\np\nq s\n",
                (1..1, 1..4),
            ),
        ] {
            for old_text in old_texts {
                assert_eq!(
                    moved_hunks(old_text, new_text),
                    std::slice::from_ref(&expected),
                    "{old_text:?} to {new_text:?}"
                );
            }
        }
    }

    #[test]
    fn test_word_diff_ranges_whitespace_modes() {
        let diff = |old_text: &str, new_text: &str, mode: WhitespaceDiffMode| {
            word_diff_ranges(
                old_text,
                new_text,
                DiffOptions {
                    whitespace_diff_mode: mode,
                    ..Default::default()
                },
            )
        };

        // Case 1: leading & trailing whitespace only
        let before = "    println!(\"hello\");\n";
        let after = "      println!(\"hello\");  \n";
        assert_eq!(
            diff(before, after, WhitespaceDiffMode::None),
            (vec![0..4, 22..23], vec![0..6, 24..27])
        );
        for mode in [
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            assert_eq!(diff(before, after, mode), (vec![], vec![]));
        }

        // Case 2: leading/trailing whitespace + code edit on same line
        let before = "let count = 1;\n";
        let after = "    let count = 2;  \n";
        assert_eq!(
            diff(before, after, WhitespaceDiffMode::None),
            (vec![12..13, 14..15], vec![0..4, 16..17, 18..21])
        );
        for mode in [
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            assert_eq!(diff(before, after, mode), (vec![12..13], vec![16..17]));
        }

        // Case 3: interior horizontal spaces only
        let before = "let x = 1;\n";
        let after = "let x         = 1;\n";
        for mode in [WhitespaceDiffMode::None, WhitespaceDiffMode::TrimWhitespace] {
            assert_eq!(diff(before, after, mode), (vec![5..6], vec![5..14]));
        }
        for mode in [
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            assert_eq!(diff(before, after, mode), (vec![], vec![]));
        }

        // Case 4: interior horizontal spaces + code edit on same line
        let before = "let total = price + tax;\n";
        let after = "let total   =   price + fee;\n";
        for mode in [WhitespaceDiffMode::None, WhitespaceDiffMode::TrimWhitespace] {
            assert_eq!(
                diff(before, after, mode),
                (vec![9..10, 11..12, 20..23], vec![9..12, 13..16, 24..27])
            );
        }
        for mode in [
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            assert_eq!(diff(before, after, mode), (vec![20..23], vec![24..27]));
        }

        // Case 5: single-line word join ("foo bar" -> "foobar")
        let before = "let foo bar = 1;\n";
        let after = "let foobar = 1;\n";
        for mode in [WhitespaceDiffMode::None, WhitespaceDiffMode::TrimWhitespace] {
            assert_eq!(diff(before, after, mode), (vec![4..11], vec![4..10]));
        }
        for mode in [
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            assert_eq!(diff(before, after, mode), (vec![4..7, 8..11], vec![4..10]));
        }

        // Case 8: multi-line word join ("foo\nbar\n" -> "foobar\n")
        assert_eq!(
            diff(
                "foo\nbar\n",
                "foobar\n",
                WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines
            ),
            (vec![0..3, 4..7], vec![0..6])
        );

        // Case 9: multi-line wrap with code edit inside wrapped statement
        let before = "let result = compute(alpha, beta, gamma);\n";
        let after = "let result = compute(\n    alpha,\n    delta,\n    gamma\n);\n";
        assert_eq!(
            diff(
                before,
                after,
                WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines
            ),
            (vec![28..32], vec![37..42])
        );

        // A removed line above an edited one that opens with the same token is highlighted whole
        assert_eq!(
            diff(
                "  \"a\": 1,\n  \"b\": 2,\n",
                "  \"b\": 3,\n",
                WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines
            ),
            (vec![2..6, 7..9, 17..18], vec![7..8])
        );

        // Case 10: re-indented block containing one edited line
        let before = "    let a = 1;\n    let b = 2;\n    let c = 3;\n";
        let after = "        let a = 1;\n        let b = 20;\n        let c = 3;\n";
        assert_eq!(
            diff(before, after, WhitespaceDiffMode::None),
            (
                vec![0..4, 14..19, 27..28, 29..34],
                vec![0..8, 18..27, 35..37, 38..47],
            )
        );
        for mode in [
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            assert_eq!(diff(before, after, mode), (vec![27..28], vec![35..37]));
        }

        // Case 14: Tabs + multi-byte UTF-8
        let before = "\tlet café = 1;\t\n";
        let after = "    let café = 2;  \n";
        assert_eq!(
            diff(before, after, WhitespaceDiffMode::None),
            (vec![0..1, 13..14, 15..17], vec![0..4, 16..17, 18..21])
        );
        for mode in [
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            assert_eq!(diff(before, after, mode), (vec![13..14], vec![16..17]));
        }
    }
}
