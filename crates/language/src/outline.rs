use crate::{BufferSnapshot, Language, Point, ToPoint, ToTreeSitterPoint};
use collections::{HashMap, HashSet};
use fuzzy_nucleo::{MaxResults, StringMatch, StringMatchCandidate, StringMatchOptions};
use gpui::{BackgroundExecutor, HighlightStyle, SharedString};
use std::{cmp::Ordering, hash::Hash, num::NonZeroUsize, ops::Range, sync::Arc};
use theme::SyntaxTheme;

const MAX_OUTLINE_SEARCH_RESULTS: NonZeroUsize = NonZeroUsize::new(100).expect("non-zero");

/// An outline of all the symbols contained in a buffer.
#[derive(Debug)]
pub struct Outline<T> {
    pub items: Vec<OutlineItem<T>>,
    /// Candidates contain the full path of each item, used for matching.
    candidates: Arc<Vec<StringMatchCandidate>>,
    /// Each item's own text, so that an ancestor cannot absorb a single word's match.
    leaf_candidates: Arc<Vec<StringMatchCandidate>>,
    /// leaf_offsets stores the byte offset within that full path where the
    /// item's own text starts. Anything before this offset is ancestor
    /// path text used purely as match context.
    leaf_offsets: Vec<usize>,
    duplicate_declarations: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct OutlineItem<T> {
    pub depth: usize,
    pub range: Range<T>,
    pub selection_range: Range<T>,
    pub source_range_for_text: Range<T>,
    pub text: SharedString,
    pub highlight_ranges: Vec<(Range<usize>, HighlightStyle)>,
    pub name_ranges: Vec<Range<usize>>,
    pub body_range: Option<Range<T>>,
    pub annotation_range: Option<Range<T>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymbolPath(pub SharedString);

/// Result of [`Outline::search`]. Real fuzzy matches are `Match`; `Ancestor`
/// rows are synthetic entries pointing at parent items, included so callers can
/// show the full path of each match (Even when the ancestor has been filtered
/// out due to not matching) but treat those synthetic ancestors differently
/// from an entry that actually matched (e.g. they are not eligible for
/// auto-selection).
#[derive(Clone, Debug)]
pub enum OutlineSearchEntry {
    Match(StringMatch),
    Ancestor { candidate_id: usize },
}

impl OutlineSearchEntry {
    pub fn candidate_id(&self) -> usize {
        match self {
            Self::Match(m) => m.candidate_id,
            Self::Ancestor { candidate_id } => *candidate_id,
        }
    }

    pub fn as_match(&self) -> Option<&StringMatch> {
        match self {
            Self::Match(m) => Some(m),
            Self::Ancestor { .. } => None,
        }
    }

    pub fn into_match(self) -> Option<StringMatch> {
        match self {
            Self::Match(m) => Some(m),
            Self::Ancestor { .. } => None,
        }
    }
}

impl<T> OutlineItem<T> {
    /// Identifies a declaration independently of the parents it is nested under.
    pub fn declaration_key(&self) -> (&Range<T>, &Range<T>, &SharedString) {
        (&self.range, &self.selection_range, &self.text)
    }
}

impl<T: ToPoint> OutlineItem<T> {
    /// Converts to an equivalent outline item, but with parameterized over Points.
    pub fn to_point(&self, buffer: &BufferSnapshot) -> OutlineItem<Point> {
        OutlineItem {
            depth: self.depth,
            range: self.range.start.to_point(buffer)..self.range.end.to_point(buffer),
            selection_range: self.selection_range.start.to_point(buffer)
                ..self.selection_range.end.to_point(buffer),
            source_range_for_text: self.source_range_for_text.start.to_point(buffer)
                ..self.source_range_for_text.end.to_point(buffer),
            text: self.text.clone(),
            highlight_ranges: self.highlight_ranges.clone(),
            name_ranges: self.name_ranges.clone(),
            body_range: self
                .body_range
                .as_ref()
                .map(|r| r.start.to_point(buffer)..r.end.to_point(buffer)),
            annotation_range: self
                .annotation_range
                .as_ref()
                .map(|r| r.start.to_point(buffer)..r.end.to_point(buffer)),
        }
    }

    pub fn body_range(&self, buffer: &BufferSnapshot) -> Option<Range<Point>> {
        if let Some(range) = self.body_range.as_ref() {
            return Some(range.start.to_point(buffer)..range.end.to_point(buffer));
        }

        let range = self.range.start.to_point(buffer)..self.range.end.to_point(buffer);
        let start_indent = buffer.indent_size_for_line(range.start.row);
        let node = buffer.syntax_ancestor(range.clone())?;

        let mut cursor = node.walk();
        loop {
            let node = cursor.node();
            if node.start_position() >= range.start.to_ts_point()
                && node.end_position() <= range.end.to_ts_point()
            {
                break;
            }
            // If we can't descend further, the current node is the most specific
            // ancestor that contains `range.start`. Bail out rather than spinning
            // forever re-checking the same node.
            if cursor
                .goto_first_child_for_point(range.start.to_ts_point())
                .is_none()
            {
                return None;
            }
        }

        if !cursor.goto_last_child() {
            return None;
        }
        let body_node = loop {
            let node = cursor.node();
            if node.child_count() > 0 {
                break node;
            }
            if !cursor.goto_previous_sibling() {
                return None;
            }
        };

        let mut start_row = body_node.start_position().row as u32;
        let mut end_row = body_node.end_position().row as u32;

        while start_row < end_row && buffer.indent_size_for_line(start_row) == start_indent {
            start_row += 1;
        }
        while start_row < end_row && buffer.indent_size_for_line(end_row - 1) == start_indent {
            end_row -= 1;
        }
        if start_row < end_row {
            return Some(Point::new(start_row, 0)..Point::new(end_row, 0));
        }
        None
    }
}

impl<T: Eq + Hash> Outline<T> {
    pub fn new(items: Vec<OutlineItem<T>>) -> Self {
        let mut seen_declarations = HashSet::default();
        let mut candidates = Vec::with_capacity(items.len());
        let mut leaf_candidates = Vec::with_capacity(items.len());
        let mut leaf_offsets = Vec::with_capacity(items.len());
        let mut path_text = String::new();
        let mut path_stack = Vec::new();

        for (id, item) in items.iter().enumerate() {
            seen_declarations.insert(item.declaration_key());
            if item.depth < path_stack.len() {
                path_stack.truncate(item.depth);
                path_text.truncate(path_stack.last().copied().unwrap_or(0));
            }
            if !path_text.is_empty() {
                path_text.push(' ');
            }
            leaf_offsets.push(path_text.len());
            path_text.push_str(&item.text);
            path_stack.push(path_text.len());
            candidates.push(StringMatchCandidate::new(id, &path_text));
            leaf_candidates.push(StringMatchCandidate::from_shared(id, item.text.clone()));
        }

        let duplicate_declarations = items.len() - seen_declarations.len();
        Self {
            items,
            candidates: Arc::new(candidates),
            leaf_candidates: Arc::new(leaf_candidates),
            leaf_offsets,
            duplicate_declarations,
        }
    }

    /// Find the most similar symbol to the provided query using normalized Levenshtein distance.
    pub fn find_most_similar(&self, query: &str) -> Option<(SymbolPath, &OutlineItem<T>)> {
        const SIMILARITY_THRESHOLD: f64 = 0.6;

        let (position, similarity) = self
            .candidates
            .iter()
            .enumerate()
            .map(|(index, candidate)| {
                let similarity = strsim::normalized_levenshtein(&candidate.string, query);
                (index, similarity)
            })
            .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap())?;

        if similarity >= SIMILARITY_THRESHOLD {
            self.candidates
                .get(position)
                .map(|candidate| SymbolPath(candidate.string.clone()))
                .zip(self.items.get(position))
        } else {
            None
        }
    }

    /// Find all outline symbols that match with the nucleo fuzzy matcher, ordered by tree position.
    /// Each real match is preceded by [`OutlineSearchEntry::Ancestor`] rows carrying parent
    /// `candidate_id`s, so callers can render tree context above the match.
    pub async fn search(
        &self,
        query: &str,
        executor: BackgroundExecutor,
    ) -> Vec<OutlineSearchEntry> {
        let query = query.trim_start();
        if query.is_empty() {
            return Vec::new();
        }
        // Single-atom queries (no whitespace) match each item's own text:
        // typing "drop" should only surface leaves that actually contain
        // "drop", not items whose ancestor path happens to.
        //
        // Multi-atom queries (whitespace-separated) use the ancestor path
        // for scoping. Rows with no match in their own text are kept as
        // context, with empty positions and zero score, so descendants
        // of a matched container surface alongside it. The
        // picker's score-based auto-select skips them so they never steal
        // focus from a row with real highlights.
        let single_atom = !query.contains(char::is_whitespace);
        let (candidates, max_results) = if single_atom {
            // Fetching one extra row per repeat is enough to include the best distinct declarations.
            let limit = MAX_OUTLINE_SEARCH_RESULTS.saturating_add(self.duplicate_declarations);
            (&self.leaf_candidates, MaxResults::Limit(limit))
        } else {
            // Any number of context-only rows can outrank a row with highlights, so the limit is
            // applied below.
            (&self.candidates, MaxResults::All)
        };
        let mut matches = fuzzy_nucleo::match_strings_async(
            candidates.clone(),
            query,
            StringMatchOptions {
                max_results,
                ..Default::default()
            },
            executor.clone(),
        )
        .await;

        if !single_atom {
            let is_highlighted = |string_match: &StringMatch| {
                string_match.positions.last().is_some_and(|position| {
                    *position >= self.leaf_offsets[string_match.candidate_id]
                })
            };
            // An ancestor can absorb the last word even when the item's own text contains it.
            let last_word = query.split_whitespace().last().unwrap_or(query);
            let unhighlighted = matches
                .iter()
                .filter(|string_match| !is_highlighted(string_match))
                .map(|string_match| self.leaf_candidates[string_match.candidate_id].clone())
                .collect();
            let mut leaf_positions = fuzzy_nucleo::match_strings_async(
                Arc::new(unhighlighted),
                last_word,
                StringMatchOptions::default(),
                executor,
            )
            .await
            .into_iter()
            .map(|leaf_match| (leaf_match.candidate_id, leaf_match.positions))
            .collect::<HashMap<_, _>>();
            // Decides which copy of a declaration is kept below. Must be stable: rows arrive ranked
            // by score.
            matches.sort_by_key(|string_match| {
                if is_highlighted(string_match) {
                    0
                } else if leaf_positions.contains_key(&string_match.candidate_id) {
                    1
                } else {
                    2
                }
            });
            for string_match in &mut matches {
                let leaf_offset = self.leaf_offsets[string_match.candidate_id];
                string_match
                    .positions
                    .retain(|position| *position >= leaf_offset);
                for position in &mut string_match.positions {
                    *position -= leaf_offset;
                }
                if string_match.positions.is_empty()
                    && let Some(positions) = leaf_positions.remove(&string_match.candidate_id)
                {
                    string_match.positions = positions;
                }
            }
        }
        if self.duplicate_declarations > 0 {
            let mut seen_declarations = HashSet::default();
            matches.retain(|string_match| {
                seen_declarations.insert(self.items[string_match.candidate_id].declaration_key())
            });
        }
        if !single_atom {
            matches.sort_by(|a, b| {
                let is_context = |string_match: &StringMatch| string_match.positions.is_empty();
                is_context(a).cmp(&is_context(b)).then_with(|| b.cmp(a))
            });
        }
        matches.truncate(MAX_OUTLINE_SEARCH_RESULTS.get());

        for string_match in &mut matches {
            string_match
                .string
                .clone_from(&self.items[string_match.candidate_id].text);
            if string_match.positions.is_empty() {
                string_match.score = 0.0;
            }
        }

        matches.sort_unstable_by_key(|m| m.candidate_id);
        expand_tree(|i| self.items[i].depth, matches)
    }
}

/// A selection range this wide covers a whole block, so it does not show that the item is named at a
/// position inside it.
pub fn selection_range_encloses_competing_declaration<T: PartialEq>(
    item: &OutlineItem<T>,
    other: &OutlineItem<T>,
    compare: &impl Fn(&T, &T) -> Ordering,
) -> bool {
    (&item.range, &item.selection_range) != (&other.range, &other.selection_range)
        && compare(&item.selection_range.start, &other.range.start).is_le()
        && compare(&other.range.end, &item.selection_range.end).is_le()
}

/// Returns the indices, outermost first, of the single ancestor chain that best describes a
/// position, shared by breadcrumbs and Go to Symbol. Merged symbol trees can have several
/// unrelated chains containing the same position.
pub fn containing_chain<T: PartialEq>(
    items: &[OutlineItem<T>],
    position: &T,
    compare: impl Fn(&T, &T) -> Ordering,
) -> Vec<usize> {
    let contains = |range: &Range<T>| {
        compare(&range.start, position).is_le() && compare(&range.end, position).is_ge()
    };
    let names_position = |item: &OutlineItem<T>| contains(&item.selection_range);
    let compare_specificity = |a: &Range<T>, b: &Range<T>| {
        compare(&a.start, &b.start).then_with(|| compare(&b.end, &a.end))
    };

    let mut chain = Vec::<usize>::new();
    let mut matching = Vec::<(usize, usize)>::new();
    for (index, item) in items.iter().enumerate() {
        while chain
            .last()
            .is_some_and(|ancestor| items[*ancestor].depth >= item.depth)
        {
            chain.pop();
        }
        if !contains(&item.range) {
            continue;
        }
        chain.push(index);
        matching.push((index, chain.len()));
    }

    let mut best = None::<(usize, usize, bool)>;
    for &(index, chain_len) in &matching {
        let item = &items[index];
        let selection_hit = names_position(item)
            && !matching.iter().any(|&(other_index, _)| {
                selection_range_encloses_competing_declaration(item, &items[other_index], &compare)
            });
        let is_better = best.is_none_or(|(best_index, best_len, best_selection_hit)| {
            let best_item = &items[best_index];
            chain_len
                .cmp(&best_len)
                .then_with(|| selection_hit.cmp(&best_selection_hit))
                .then_with(|| {
                    if selection_hit {
                        compare_specificity(&item.selection_range, &best_item.selection_range)
                    } else {
                        Ordering::Equal
                    }
                })
                .then_with(|| compare_specificity(&item.range, &best_item.range))
                .is_gt()
        });
        if is_better {
            best = Some((index, chain_len, selection_hit));
        }
    }

    let Some((best_index, _, _)) = best else {
        return Vec::new();
    };
    let mut best_chain = vec![best_index];
    let mut depth = items[best_index].depth;
    for (index, item) in items[..best_index].iter().enumerate().rev() {
        if item.depth < depth {
            depth = item.depth;
            if contains(&item.range) {
                best_chain.push(index);
            }
        }
    }
    best_chain.reverse();
    best_chain
}

pub fn highlight_ranges_from_text(
    text: &str,
    language: &Arc<Language>,
    syntax_theme: &SyntaxTheme,
) -> Vec<(Range<usize>, HighlightStyle)> {
    language
        .highlight_text(text, 0..text.len())
        .filter_map(|(range, highlight_id)| Some((range, *syntax_theme.get(highlight_id)?)))
        .collect()
}

/// Interleaves synthetic [`OutlineSearchEntry::Ancestor`] rows before each match so callers
/// can render the parent chain as tree context above the match.
///
/// `matches` must be sorted ascending by `candidate_id` (which is what
/// [`Outline::search`] produces), this is so that we preserve the tree
/// structure of the outline. `depth_at` returns the tree depth for the item at
/// a given candidate index. Ancestors that already appear earlier in the output
/// either as their own match or as an ancestor of an earlier match, are not
/// duplicated.
fn expand_tree(
    depth_at: impl Fn(usize) -> usize,
    matches: Vec<StringMatch>,
) -> Vec<OutlineSearchEntry> {
    debug_assert!(matches.is_sorted_by_key(|m| m.candidate_id));
    let mut out = Vec::with_capacity(matches.len());
    let mut prev_item_ix = 0;
    for string_match in matches {
        let insertion_ix = out.len();
        let mut cur_depth = depth_at(string_match.candidate_id);
        for ix in (prev_item_ix..string_match.candidate_id).rev() {
            if cur_depth == 0 {
                break;
            }
            if depth_at(ix) == cur_depth - 1 {
                out.insert(
                    insertion_ix,
                    OutlineSearchEntry::Ancestor { candidate_id: ix },
                );
                cur_depth -= 1;
            }
        }
        prev_item_ix = string_match.candidate_id + 1;
        out.push(OutlineSearchEntry::Match(string_match));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Buffer, rust_lang};
    use gpui::{AppContext as _, TestAppContext};

    #[gpui::test]
    fn test_body_range_hangs_when_outline_range_is_inside_leaf_node(cx: &mut TestAppContext) {
        let text = "fn main() { let completion = 1; }";
        let buffer = cx.new(|cx| Buffer::local(text, cx).with_language(rust_lang(), cx));
        let snapshot = buffer.update(cx, |buffer, _| buffer.snapshot());
        let identifier_start = text.find("completion").unwrap() + 1;
        let identifier_end = identifier_start + 1;
        let range =
            snapshot.offset_to_point(identifier_start)..snapshot.offset_to_point(identifier_end);

        let item = OutlineItem {
            depth: 0,
            range: range.clone(),
            selection_range: range.clone(),
            source_range_for_text: range,
            text: "completion".into(),
            highlight_ranges: Vec::new(),
            name_ranges: Vec::new(),
            body_range: None,
            annotation_range: None,
        };

        assert_eq!(item.body_range(&snapshot), None);
    }

    #[gpui::test]
    async fn test_entries_with_no_names(cx: &mut TestAppContext) {
        let outline = Outline::new(vec![
            OutlineItem {
                depth: 0,
                range: Point::new(0, 0)..Point::new(5, 0),
                selection_range: Point::new(0, 6)..Point::new(0, 9),
                source_range_for_text: Point::new(0, 0)..Point::new(0, 9),
                text: "class Foo".into(),
                highlight_ranges: vec![],
                name_ranges: vec![6..9],
                body_range: None,
                annotation_range: None,
            },
            OutlineItem {
                depth: 0,
                range: Point::new(2, 0)..Point::new(2, 7),
                selection_range: Point::new(2, 0)..Point::new(2, 7),
                source_range_for_text: Point::new(0, 0)..Point::new(0, 7),
                text: "private".into(),
                highlight_ranges: vec![],
                name_ranges: vec![],
                body_range: None,
                annotation_range: None,
            },
        ]);
        assert!(
            outline.search("", cx.executor()).await.is_empty(),
            "empty queries return no matches; the picker handles 'show all' itself",
        );
        assert_eq!(
            outline
                .search("foo", cx.executor())
                .await
                .into_iter()
                .filter_map(OutlineSearchEntry::into_match)
                .map(|m| m.string)
                .collect::<Vec<SharedString>>(),
            vec![SharedString::from("class Foo")],
            "'private' (empty name_ranges) is correctly excluded; only the matching 'class Foo' is returned",
        );
    }

    #[test]
    fn test_find_most_similar_with_low_similarity() {
        let outline = Outline::new(vec![
            OutlineItem {
                depth: 0,
                range: Point::new(0, 0)..Point::new(5, 0),
                selection_range: Point::new(0, 3)..Point::new(0, 10),
                source_range_for_text: Point::new(0, 0)..Point::new(0, 10),
                text: "fn process".into(),
                highlight_ranges: vec![],
                name_ranges: vec![3..10],
                body_range: None,
                annotation_range: None,
            },
            OutlineItem {
                depth: 0,
                range: Point::new(7, 0)..Point::new(12, 0),
                selection_range: Point::new(0, 7)..Point::new(0, 20),
                source_range_for_text: Point::new(0, 0)..Point::new(0, 20),
                text: "struct DataProcessor".into(),
                highlight_ranges: vec![],
                name_ranges: vec![7..20],
                body_range: None,
                annotation_range: None,
            },
        ]);
        assert_eq!(
            outline.find_most_similar("pub fn process"),
            Some((SymbolPath("fn process".into()), &outline.items[0]))
        );
        assert_eq!(
            outline.find_most_similar("async fn process"),
            Some((SymbolPath("fn process".into()), &outline.items[0])),
        );
        assert_eq!(
            outline.find_most_similar("struct Processor"),
            Some((SymbolPath("struct DataProcessor".into()), &outline.items[1]))
        );
        assert_eq!(outline.find_most_similar("struct User"), None);
        assert_eq!(outline.find_most_similar("struct"), None);
    }

    #[test]
    fn test_highlight_ranges_from_text() {
        let language = rust_lang();
        let keyword = HighlightStyle::color(gpui::Hsla::from(gpui::rgba(0x100000ff)));
        let type_style = HighlightStyle::color(gpui::Hsla::from(gpui::rgba(0x200000ff)));
        let theme = SyntaxTheme::new([
            ("keyword".to_string(), keyword),
            ("type".to_string(), type_style),
        ]);
        language.set_theme(&theme);

        let text = "impl LspCommand for GetIncomingCalls";
        assert_eq!(
            highlight_ranges_from_text(text, &language, &theme),
            vec![
                (0..4, keyword),
                (5..15, type_style),
                (16..19, keyword),
                (20..36, type_style),
            ]
        );

        let text = "pub struct OutlineItem";
        assert_eq!(
            highlight_ranges_from_text(text, &language, &theme),
            vec![(0..3, keyword), (4..10, keyword), (11..22, type_style)]
        );

        assert_eq!(
            highlight_ranges_from_text("", &language, &theme),
            Vec::new()
        );
    }

    fn test_item(depth: usize, row: u32, end_column: u32, text: &str) -> OutlineItem<Point> {
        let range = Point::new(row, 0)..Point::new(row, end_column);
        OutlineItem {
            depth,
            selection_range: range.clone(),
            source_range_for_text: range.clone(),
            range,
            text: text.to_string().into(),
            highlight_ranges: vec![],
            name_ranges: vec![0..text.len()],
            body_range: None,
            annotation_range: None,
        }
    }

    fn matched_texts(outline: &Outline<Point>, entries: &[OutlineSearchEntry]) -> Vec<String> {
        entries
            .iter()
            .filter(|entry| entry.as_match().is_some())
            .map(|entry| outline.items[entry.candidate_id()].text.to_string())
            .collect()
    }

    #[gpui::test]
    async fn test_search_deduplicates_declarations_before_the_result_cap(cx: &mut TestAppContext) {
        let mut items = Vec::new();
        for parent in 0..120 {
            items.push(test_item(0, 1000 + parent, 1, "S"));
            items.push(test_item(1, 1, 3, "foo"));
        }
        items.push(test_item(0, 500, 19, "f________o________o"));
        let outline = Outline::new(items);

        let matches = outline.search("foo", cx.executor()).await;
        assert_eq!(
            matched_texts(&outline, &matches),
            ["foo", "f________o________o"]
        );
    }

    #[gpui::test]
    async fn test_search_keeps_every_ancestry_of_a_repeated_declaration(cx: &mut TestAppContext) {
        let outline = Outline::new(vec![
            test_item(0, 0, 5, "Alpha"),
            test_item(1, 5, 6, "shared"),
            test_item(0, 10, 4, "Beta"),
            test_item(1, 5, 6, "shared"),
        ]);

        for (query, parent) in [("Alpha shared", 0), ("Beta shared", 2)] {
            let matches = outline.search(query, cx.executor()).await;
            assert_eq!(
                matches
                    .iter()
                    .map(|entry| (entry.candidate_id(), entry.as_match().is_some()))
                    .collect::<Vec<_>>(),
                [(parent, false), (parent + 1, true)],
                "query: {query:?}"
            );
        }

        let matches = outline.search("shared", cx.executor()).await;
        assert_eq!(matched_texts(&outline, &matches), ["shared"]);
    }

    #[gpui::test]
    async fn test_search_keeps_a_leaf_match_when_another_path_matches_the_parent(
        cx: &mut TestAppContext,
    ) {
        let outline = Outline::new(vec![
            test_item(0, 0, 3, "Foo"),
            test_item(1, 5, 6, "getFoo"),
            test_item(0, 1, 10, "FooService"),
            test_item(1, 5, 6, "getFoo"),
        ]);

        let matches = outline.search("foo", cx.executor()).await;
        assert_eq!(
            matched_texts(&outline, &matches),
            ["Foo", "FooService", "getFoo"]
        );
    }

    #[gpui::test]
    async fn test_single_word_search_matches_item_text_before_the_result_cap(
        cx: &mut TestAppContext,
    ) {
        let outline = Outline::new(vec![
            test_item(0, 0, 1, "class Demo"),
            test_item(1, 1, 1, "def __init__"),
            test_item(2, 2, 1, "value"),
            test_item(2, 3, 1, "getinit"),
        ]);
        let matches = outline.search("init", cx.executor()).await;
        assert_eq!(
            matched_texts(&outline, &matches),
            ["def __init__", "getinit"]
        );
        assert_eq!(
            matches
                .iter()
                .find(|entry| entry.candidate_id() == 3)
                .and_then(|entry| entry.as_match())
                .map(|string_match| string_match.positions.as_slice()),
            Some([3, 4, 5, 6].as_slice())
        );

        let mut items = vec![test_item(0, 0, 1, "Foo")];
        items.extend((1..=99).map(|row| test_item(1, row, 1, &format!("bar{row}"))));
        items.push(test_item(0, 100, 19, "f________o________o"));
        let outline = Outline::new(items);
        let matches = outline.search("foo", cx.executor()).await;
        assert_eq!(
            matched_texts(&outline, &matches),
            ["Foo", "f________o________o"]
        );
    }

    #[gpui::test]
    async fn test_search_caps_context_only_matches_before_direct_matches(cx: &mut TestAppContext) {
        for (repeats_leaf, context_count) in [(true, 0), (true, 98), (true, 99), (false, 99)] {
            let mut items = vec![test_item(0, 0, 3, "FooBar")];
            if repeats_leaf {
                items.push(test_item(1, 5, 6, "getbar"));
            }
            items.extend(
                (1..=context_count).map(|index| test_item(1, 20 + index, 1, &format!("x{index}"))),
            );
            let parent = items.len();
            items.push(test_item(0, 1, 3, "Foo"));
            items.push(test_item(1, 5, 6, "getbar"));
            let outline = Outline::new(items);

            let entries = outline.search("foo bar", cx.executor()).await;
            let case = format!("repeats_leaf: {repeats_leaf}, context_count: {context_count}");
            let (direct, context): (Vec<_>, Vec<_>) = entries
                .iter()
                .filter_map(OutlineSearchEntry::as_match)
                .partition(|string_match| !string_match.positions.is_empty());
            assert_eq!(
                direct
                    .iter()
                    .map(|string_match| (string_match.candidate_id, string_match.positions.clone()))
                    .collect::<Vec<_>>(),
                [(0, vec![0, 1, 2, 3, 4, 5]), (parent + 1, vec![3, 4, 5])],
                "{case}"
            );
            assert_eq!(context.len(), (context_count as usize).min(98), "{case}");
            assert!(
                context.iter().all(|string_match| string_match.score == 0.0),
                "{case}"
            );
            assert!(
                entries.is_sorted_by_key(|entry| entry.candidate_id()),
                "{case}"
            );
        }
    }

    #[gpui::test]
    async fn test_search_caps_the_weakest_direct_matches_first(cx: &mut TestAppContext) {
        let mut items = vec![test_item(0, 0, 1, "Foo bar")];
        items.extend((1..=150).map(|row| test_item(1, row, 1, "x")));
        items.push(test_item(0, 200, 1, "Foo"));
        items.extend((201..=500).map(|row| {
            let text = if row % 3 == 0 { "b_ar" } else { "b__a__r" };
            test_item(1, row, 1, text)
        }));
        let outline = Outline::new(items);

        let matches = outline.search("foo bar", cx.executor()).await;
        let mut expected = vec!["Foo bar"];
        expected.resize(100, "b_ar");
        assert_eq!(matched_texts(&outline, &matches), expected);
    }

    #[gpui::test]
    async fn test_search_highlights_the_last_word_when_an_ancestor_matches_it_too(
        cx: &mut TestAppContext,
    ) {
        for sibling_count in [0, 99] {
            let mut items = vec![
                test_item(0, 0, 1, "class Demo"),
                test_item(1, 1, 1, "def __init__"),
                test_item(2, 2, 1, "getinit"),
            ];
            items.extend(
                (0..sibling_count).map(|index| test_item(2, 3 + index, 1, &format!("x{index}"))),
            );
            let outline = Outline::new(items);

            let entries = outline.search("demo init", cx.executor()).await;
            let highlighted = entries
                .iter()
                .filter_map(OutlineSearchEntry::as_match)
                .filter(|string_match| !string_match.positions.is_empty())
                .map(|string_match| (string_match.string.as_str(), string_match.positions.clone()))
                .collect::<Vec<_>>();
            assert_eq!(
                highlighted,
                [
                    ("def __init__", vec![6, 7, 8, 9]),
                    ("getinit", vec![3, 4, 5, 6]),
                ],
                "sibling_count: {sibling_count}"
            );
        }
    }

    #[gpui::test]
    async fn test_search_cap_keeps_the_highest_ids_among_tied_matches(cx: &mut TestAppContext) {
        let outline = Outline::new(
            (0..101)
                .chain(std::iter::once(100))
                .map(|row| test_item(0, row, 3, "foo"))
                .collect::<Vec<_>>(),
        );

        let matches = outline.search("foo", cx.executor()).await;
        assert_eq!(
            matches
                .iter()
                .map(|entry| outline.items[entry.candidate_id()].range.start.row)
                .collect::<Vec<_>>(),
            (1..=100).collect::<Vec<_>>()
        );
    }

    #[gpui::test]
    async fn test_multi_word_search_preserves_score_order_among_direct_matches(
        cx: &mut TestAppContext,
    ) {
        for (query, parents, weaker_match, expected) in [
            (
                "foo bar",
                vec!["mod bar", "fn foo", "mod foo"],
                "fn b__a__r",
                (1, vec![3, 4, 5]),
            ),
            // `__init__` absorbs the last word of the query, which `getinit` contains too.
            (
                "demo init",
                vec!["class Demo", "def __init__", "getinit", "class Demo"],
                "i__n__i__t",
                (2, vec![3, 4, 5, 6]),
            ),
        ] {
            let last_parent = parents.len() - 1;
            let mut items = parents
                .into_iter()
                .enumerate()
                .map(|(index, text)| {
                    let depth = if index == last_parent { 0 } else { index };
                    test_item(depth, index as u32, 1, text)
                })
                .collect::<Vec<_>>();
            items.extend(
                (0..100)
                    .map(|index| test_item(1, 10 + index, 1, &format!("{weaker_match}{index}"))),
            );
            let outline = Outline::new(items);

            let entries = outline.search(query, cx.executor()).await;
            let matches = entries
                .iter()
                .filter_map(OutlineSearchEntry::as_match)
                .map(|string_match| (string_match.candidate_id, string_match.positions.clone()))
                .collect::<Vec<_>>();
            assert_eq!(matches.len(), 100, "query: {query:?}");
            assert!(matches.contains(&expected), "query: {query:?}");
        }
    }

    #[gpui::test]
    async fn test_multi_word_search_keeps_the_best_copy_of_a_declaration(cx: &mut TestAppContext) {
        let mut items = vec![
            test_item(0, 0, 1, "mod b_a_r"),
            test_item(1, 1, 1, "fn foo"),
            test_item(0, 2, 1, "mod bar"),
            test_item(1, 1, 1, "fn foo"),
        ];
        // An unstable sort only reorders the copies when enough other rows have to move.
        items.push(test_item(0, 3, 1, "mod bar foo"));
        items.extend((0..60).map(|index| test_item(1, 10 + index, 1, &format!("x{index}"))));
        let outline = Outline::new(items);

        let entries = outline.search("bar foo", cx.executor()).await;
        let copies = entries
            .iter()
            .filter_map(OutlineSearchEntry::as_match)
            .map(|string_match| string_match.candidate_id)
            .filter(|candidate_id| [1, 3].contains(candidate_id))
            .collect::<Vec<_>>();
        assert_eq!(copies, [3]);
    }
}
