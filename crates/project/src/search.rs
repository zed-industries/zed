use aho_corasick::{AhoCorasick, AhoCorasickBuilder};
use anyhow::{Ok, Result};
use client::proto;
use fancy_regex::{Captures, Expander, Regex, RegexBuilder, RegexInput};
use gpui::Entity;
use itertools::Itertools as _;
use language::{Buffer, BufferSnapshot, CharKind};
use smol::future::yield_now;
use std::{
    borrow::Cow,
    collections::BTreeSet,
    io::{self, Read},
    ops::Range,
    sync::{Arc, LazyLock},
};
use text::Anchor;
use util::{
    ResultExt as _,
    paths::{PathMatcher, PathStyle},
    rel_path::RelPath,
};

#[derive(Debug)]
pub enum SearchResult {
    Buffer {
        buffer: Entity<Buffer>,
        ranges: Vec<Range<Anchor>>,
    },
    LimitReached,
    WaitingForScan,
    Searching,
}

#[derive(Clone, Copy, PartialEq)]
pub enum SearchInputKind {
    Query,
    Include,
    Exclude,
}

#[derive(Clone, Debug)]
pub struct SearchInputs {
    query: Arc<str>,
    files_to_include: PathMatcher,
    files_to_exclude: PathMatcher,
    match_full_paths: bool,
    scope: SearchScope,
}

#[derive(Clone, Debug)]
pub enum SearchScope {
    Project {
        /// Skip paths the worktree scan identified as symlinks below the project roots.
        skip_symlinks: bool,
    },
    OpenBuffers(Vec<Entity<Buffer>>),
}

impl From<Option<Vec<Entity<Buffer>>>> for SearchScope {
    fn from(buffers: Option<Vec<Entity<Buffer>>>) -> Self {
        match buffers {
            Some(buffers) => Self::OpenBuffers(buffers),
            None => Self::Project {
                skip_symlinks: false,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchPositionHint {
    Line(u32),
    ByteOffset(usize),
}

impl Default for MatchPositionHint {
    fn default() -> Self {
        Self::Line(0)
    }
}

impl SearchInputs {
    pub fn as_str(&self) -> &str {
        self.query.as_ref()
    }
    pub fn files_to_include(&self) -> &PathMatcher {
        &self.files_to_include
    }
    pub fn files_to_exclude(&self) -> &PathMatcher {
        &self.files_to_exclude
    }
    pub fn buffers(&self) -> Option<&Vec<Entity<Buffer>>> {
        match &self.scope {
            SearchScope::OpenBuffers(buffers) => Some(buffers),
            SearchScope::Project { .. } => None,
        }
    }
}
#[derive(Clone, Debug)]
pub enum SearchQuery {
    Text {
        search: AhoCorasick,
        replacement: Option<String>,
        whole_word: bool,
        case_sensitive: bool,
        include_ignored: bool,
        inner: SearchInputs,
    },
    Regex {
        regex: Regex,
        replacement: Option<String>,
        /// `replacement` with escape sequences resolved and capture references delimited, ready
        /// for `Captures::expand`. Only set for queries that are not `escaped`.
        replacement_template: Option<String>,
        whole_word: bool,
        case_sensitive: bool,
        include_ignored: bool,
        one_match_per_line: bool,
        inner: SearchInputs,
        escaped: bool,
    },
}

static WORD_MATCH_TEST: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"\B")
        .build()
        .expect("Failed to create WORD_MATCH_TEST")
});

impl SearchQuery {
    /// Create a text query
    ///
    /// If `match_full_paths` is true, include/exclude patterns will always be matched against fully qualified project paths beginning with a project root.
    /// If `match_full_paths` is false, patterns will be matched against worktree-relative paths.
    pub fn text(
        query: impl ToString,
        whole_word: bool,
        case_sensitive: bool,
        include_ignored: bool,
        files_to_include: PathMatcher,
        files_to_exclude: PathMatcher,
        match_full_paths: bool,
        scope: impl Into<SearchScope>,
    ) -> Result<Self> {
        let mut query = query.to_string();
        text::LineEnding::normalize(&mut query);
        if !case_sensitive && !query.is_ascii() {
            // AhoCorasickBuilder doesn't support case-insensitive search with unicode characters
            // Fallback to regex search as recommended by
            // https://docs.rs/aho-corasick/1.1/aho_corasick/struct.AhoCorasickBuilder.html#method.ascii_case_insensitive
            return Self::escaped_regex(
                query,
                whole_word,
                case_sensitive,
                include_ignored,
                files_to_include,
                files_to_exclude,
                match_full_paths,
                scope,
            );
        }
        let search = AhoCorasickBuilder::new()
            .ascii_case_insensitive(!case_sensitive)
            .build([&query])?;
        let inner = SearchInputs {
            query: query.into(),
            files_to_exclude,
            files_to_include,
            match_full_paths,
            scope: scope.into(),
        };
        Ok(Self::Text {
            search,
            replacement: None,
            whole_word,
            case_sensitive,
            include_ignored,
            inner,
        })
    }

    /// Create a regex query
    ///
    /// If `match_full_paths` is true, include/exclude patterns will be matched against fully qualified project paths
    /// beginning with a project root name. If false, they will be matched against project-relative paths (which don't start
    /// with their respective project root).
    pub fn regex(
        query: impl ToString,
        whole_word: bool,
        case_sensitive: bool,
        include_ignored: bool,
        one_match_per_line: bool,
        files_to_include: PathMatcher,
        files_to_exclude: PathMatcher,
        match_full_paths: bool,
        scope: impl Into<SearchScope>,
    ) -> Result<Self> {
        let query = query.to_string();
        let inner = SearchInputs {
            query: Arc::from(query.as_str()),
            files_to_include,
            files_to_exclude,
            match_full_paths,
            scope: scope.into(),
        };
        Self::build_regex(
            query,
            whole_word,
            case_sensitive,
            include_ignored,
            one_match_per_line,
            inner,
            false,
        )
    }

    /// Create a regex query from a literal string, escaping any regex
    /// metacharacters so that the resulting query matches the literal text.
    ///
    /// Unlike `regex`, the query stored on the resulting `SearchQuery` is the
    /// original unescaped text, so `as_str` returns what the user typed.
    pub fn escaped_regex(
        query: impl ToString,
        whole_word: bool,
        case_sensitive: bool,
        include_ignored: bool,
        files_to_include: PathMatcher,
        files_to_exclude: PathMatcher,
        match_full_paths: bool,
        scope: impl Into<SearchScope>,
    ) -> Result<Self> {
        let mut query = query.to_string();
        text::LineEnding::normalize(&mut query);
        let inner = SearchInputs {
            query: Arc::from(query.as_str()),
            files_to_include,
            files_to_exclude,
            match_full_paths,
            scope: scope.into(),
        };
        Self::build_regex(
            regex::escape(&query),
            whole_word,
            case_sensitive,
            include_ignored,
            false,
            inner,
            true,
        )
    }

    fn build_regex(
        mut pattern: String,
        whole_word: bool,
        mut case_sensitive: bool,
        include_ignored: bool,
        one_match_per_line: bool,
        inner: SearchInputs,
        escaped: bool,
    ) -> Result<Self> {
        if let Some((case_sensitive_from_pattern, new_pattern)) =
            Self::case_sensitive_from_pattern(&pattern)
        {
            case_sensitive = case_sensitive_from_pattern;
            pattern = new_pattern
        }

        if whole_word {
            let mut word_pattern = String::new();
            if let Some(first) = pattern.get(0..1)
                && WORD_MATCH_TEST.is_match(first).is_ok_and(|x| !x)
            {
                word_pattern.push_str("\\b");
            }
            word_pattern.push_str(&pattern);
            if let Some(last) = pattern.get(pattern.len() - 1..)
                && WORD_MATCH_TEST.is_match(last).is_ok_and(|x| !x)
            {
                word_pattern.push_str("\\b");
            }
            pattern = word_pattern
        }

        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(!case_sensitive)
            .multi_line(true)
            .crlf(true)
            .build()?;
        Ok(Self::Regex {
            regex,
            replacement: None,
            replacement_template: None,
            whole_word,
            case_sensitive,
            include_ignored,
            inner,
            one_match_per_line,
            escaped,
        })
    }

    /// Extracts case sensitivity settings from pattern items in the provided
    /// query and returns the same query, with the pattern items removed.
    ///
    /// The following pattern modifiers are supported:
    ///
    /// - `\c` (case_sensitive: false)
    /// - `\C` (case_sensitive: true)
    ///
    /// If no pattern item were found, `None` will be returned.
    fn case_sensitive_from_pattern(query: &str) -> Option<(bool, String)> {
        if !(query.contains("\\c") || query.contains("\\C")) {
            return None;
        }

        let mut was_escaped = false;
        let mut new_query = String::new();
        let mut is_case_sensitive = None;

        for c in query.chars() {
            if was_escaped {
                if c == 'c' {
                    is_case_sensitive = Some(false);
                } else if c == 'C' {
                    is_case_sensitive = Some(true);
                } else {
                    new_query.push('\\');
                    new_query.push(c);
                }
                was_escaped = false
            } else if c == '\\' {
                was_escaped = true
            } else {
                new_query.push(c);
            }
        }

        is_case_sensitive.map(|c| (c, new_query))
    }

    pub fn from_proto(message: proto::SearchQuery, path_style: PathStyle) -> Result<Self> {
        let files_to_include = if message.files_to_include.is_empty() {
            message
                .files_to_include_legacy
                .split(',')
                .map(str::trim)
                .filter(|&glob_str| !glob_str.is_empty())
                .map(|s| s.to_string())
                .collect()
        } else {
            message.files_to_include
        };

        let files_to_exclude = if message.files_to_exclude.is_empty() {
            message
                .files_to_exclude_legacy
                .split(',')
                .map(str::trim)
                .filter(|&glob_str| !glob_str.is_empty())
                .map(|s| s.to_string())
                .collect()
        } else {
            message.files_to_exclude
        };

        let scope = SearchScope::Project {
            skip_symlinks: message.skip_symlinks,
        };
        if message.regex {
            Self::regex(
                message.query,
                message.whole_word,
                message.case_sensitive,
                message.include_ignored,
                false,
                PathMatcher::new(files_to_include, path_style)?,
                PathMatcher::new(files_to_exclude, path_style)?,
                message.match_full_paths,
                scope,
            )
        } else {
            Self::text(
                message.query,
                message.whole_word,
                message.case_sensitive,
                message.include_ignored,
                PathMatcher::new(files_to_include, path_style)?,
                PathMatcher::new(files_to_exclude, path_style)?,
                message.match_full_paths,
                scope,
            )
        }
    }

    pub fn with_replacement(mut self, new_replacement: String) -> Self {
        match &mut self {
            Self::Text { replacement, .. } => *replacement = Some(new_replacement),
            Self::Regex {
                regex,
                replacement,
                replacement_template,
                escaped,
                ..
            } => {
                // Prepared here rather than in `replacements_for`, which runs for every searched range.
                *replacement_template =
                    (!*escaped).then(|| prepare_replacement_template(regex, &new_replacement));
                *replacement = Some(new_replacement);
            }
        }
        self
    }

    pub fn to_proto(&self) -> proto::SearchQuery {
        let mut files_to_include = self.files_to_include().sources();
        let mut files_to_exclude = self.files_to_exclude().sources();
        proto::SearchQuery {
            query: self.as_str().to_string(),
            regex: self.is_regex(),
            whole_word: self.whole_word(),
            case_sensitive: self.case_sensitive(),
            include_ignored: self.include_ignored(),
            files_to_include: files_to_include.clone().map(ToOwned::to_owned).collect(),
            files_to_exclude: files_to_exclude.clone().map(ToOwned::to_owned).collect(),
            match_full_paths: self.match_full_paths(),
            skip_symlinks: self.skip_symlinks(),
            // Populate legacy fields for backwards compatibility
            files_to_include_legacy: files_to_include.join(","),
            files_to_exclude_legacy: files_to_exclude.join(","),
        }
    }

    pub async fn detect(
        &self,
        reader: &mut (dyn Read + Send),
    ) -> Result<Option<MatchPositionHint>> {
        let query_str = self.as_str();
        if query_str.is_empty() {
            return Ok(None);
        }

        match self {
            Self::Text { search, .. } if !query_str.contains('\n') => {
                detect_single_line(search, reader).await
            }
            Self::Text { search, .. } => {
                let mut text = read_to_string(reader).await?;
                text::LineEnding::normalize(&mut text);
                if search.is_match(&text) {
                    Ok(Some(MatchPositionHint::default()))
                } else {
                    Ok(None)
                }
            }
            Self::Regex { regex, .. } => {
                let mut text = read_to_string(reader).await?;
                text::LineEnding::normalize(&mut text);
                if let Some(m) = regex.find(&text)? {
                    Ok(Some(MatchPositionHint::ByteOffset(m.start())))
                } else {
                    Ok(None)
                }
            }
        }
    }
    /// Returns the replacement text for this `SearchQuery`.
    pub fn replacement(&self) -> Option<&str> {
        match self {
            SearchQuery::Text { replacement, .. } | SearchQuery::Regex { replacement, .. } => {
                replacement.as_deref()
            }
        }
    }
    /// Returns the range and the replacement of the first match in each of the `hits`, which have to
    /// be in ascending order. Hits that the regex doesn't match (anymore) are left out.
    ///
    /// Lookaround can inspect all of the text that was searched, so `text` has to be exactly that.
    pub fn replacements_for(
        &self,
        text: &str,
        hits: impl IntoIterator<Item = Range<usize>>,
    ) -> Vec<(Range<usize>, String)> {
        let Self::Regex {
            regex,
            replacement_template: Some(template),
            ..
        } = self
        else {
            return Vec::new();
        };

        // Matching right at a hit is enough to find what the search found there, without going
        // through all of the text again. That fails if the hit was edited since, and it can capture
        // something else if the pattern contains `\K`, which moves the start of a match, or `\G`,
        // which depends on where the previous match ended.
        let pattern = regex.as_str();
        let can_match_at_hit = !pattern.contains(r"\K") && !pattern.contains(r"\G");
        let mut all_matches = regex
            .captures_iter(text)
            .filter_map(|captures| captures.log_err())
            .filter_map(|captures| Some((captures.get(0)?.range(), captures)))
            .peekable();

        hits.into_iter()
            .filter_map(|hit| {
                let match_at_hit = can_match_at_hit
                    .then(|| RegexInput::new(text).from_pos(hit.start).anchored(true))
                    .and_then(|input| regex.captures_input(input).log_err().flatten())
                    .filter(|captures| captures.get(0).is_some_and(|m| m.range() == hit));
                let (range, captures) = if let Some(captures) = match_at_hit {
                    (hit, captures)
                } else {
                    while all_matches
                        .next_if(|(range, _)| range.start < hit.start)
                        .is_some()
                    {}
                    all_matches.next_if(|(range, _)| range.end <= hit.end)?
                };
                let mut replacement = String::new();
                captures.expand(template, &mut replacement);
                Some((range, replacement))
            })
            .collect()
    }

    pub async fn search(
        &self,
        buffer: &BufferSnapshot,
        subrange: Option<Range<usize>>,
    ) -> Vec<Range<usize>> {
        self.search_with_limit(buffer, subrange, usize::MAX).await
    }

    /// Like [`Self::search`], but stops after finding `max_matches` matches.
    pub async fn search_with_limit(
        &self,
        buffer: &BufferSnapshot,
        subrange: Option<Range<usize>>,
        max_matches: usize,
    ) -> Vec<Range<usize>> {
        const YIELD_INTERVAL: usize = 20000;

        if self.as_str().is_empty() || max_matches == 0 {
            return Default::default();
        }

        let range_offset = subrange.as_ref().map(|r| r.start).unwrap_or(0);
        let rope = if let Some(range) = subrange {
            buffer.as_rope().slice(range)
        } else {
            buffer.as_rope().clone()
        };

        let mut matches = Vec::new();
        match self {
            Self::Text {
                search, whole_word, ..
            } => {
                for (ix, mat) in search
                    .stream_find_iter(rope.bytes_in_range(0..rope.len()))
                    .enumerate()
                {
                    if (ix + 1) % YIELD_INTERVAL == 0 {
                        yield_now().await;
                    }

                    let mat = mat.unwrap();
                    if *whole_word {
                        let classifier = buffer.char_classifier_at(range_offset + mat.start());

                        let prev_kind = rope
                            .reversed_chars_at(mat.start())
                            .next()
                            .map(|c| classifier.kind(c));
                        let start_kind =
                            classifier.kind(rope.chars_at(mat.start()).next().unwrap());
                        let end_kind =
                            classifier.kind(rope.reversed_chars_at(mat.end()).next().unwrap());
                        let next_kind = rope.chars_at(mat.end()).next().map(|c| classifier.kind(c));
                        if (Some(start_kind) == prev_kind && start_kind == CharKind::Word)
                            || (Some(end_kind) == next_kind && end_kind == CharKind::Word)
                        {
                            continue;
                        }
                    }
                    matches.push(mat.start()..mat.end());
                    if matches.len() >= max_matches {
                        break;
                    }
                }
            }

            Self::Regex {
                regex,
                one_match_per_line,
                ..
            } => {
                let text = rope.to_string();
                let mut seen_lines = BTreeSet::default();
                for (ix, mat) in regex.find_iter(&text).enumerate() {
                    if (ix + 1) % YIELD_INTERVAL == 0 {
                        yield_now().await;
                    }

                    if let std::result::Result::Ok(mat) = mat {
                        let should_push = if *one_match_per_line {
                            // Ensure that only one match per line is returned.
                            // Match offsets are relative to `text`, so convert
                            // them to buffer offsets before looking up the row,
                            // otherwise we could end up marking rows before
                            // `subrange` as seen.
                            let pos = buffer.offset_to_point(range_offset + mat.start());
                            seen_lines.insert(pos.row)
                        } else {
                            true
                        };
                        if should_push {
                            matches.push(mat.start()..mat.end());
                            if matches.len() >= max_matches {
                                break;
                            }
                        }
                    }
                }
            }
        }

        matches
    }

    pub fn is_empty(&self) -> bool {
        self.as_str().is_empty()
    }

    pub fn as_str(&self) -> &str {
        self.as_inner().as_str()
    }

    pub fn whole_word(&self) -> bool {
        match self {
            Self::Text { whole_word, .. } => *whole_word,
            Self::Regex { whole_word, .. } => *whole_word,
        }
    }

    pub fn case_sensitive(&self) -> bool {
        match self {
            Self::Text { case_sensitive, .. } => *case_sensitive,
            Self::Regex { case_sensitive, .. } => *case_sensitive,
        }
    }

    pub fn include_ignored(&self) -> bool {
        match self {
            Self::Text {
                include_ignored, ..
            } => *include_ignored,
            Self::Regex {
                include_ignored, ..
            } => *include_ignored,
        }
    }

    pub fn is_regex(&self) -> bool {
        matches!(self, Self::Regex { .. })
    }

    pub fn replacement_requires_context(&self) -> bool {
        matches!(self, Self::Regex { escaped: false, .. })
    }

    pub fn files_to_include(&self) -> &PathMatcher {
        self.as_inner().files_to_include()
    }

    pub fn files_to_exclude(&self) -> &PathMatcher {
        self.as_inner().files_to_exclude()
    }

    pub fn buffers(&self) -> Option<&Vec<Entity<Buffer>>> {
        self.as_inner().buffers()
    }

    pub fn is_opened_only(&self) -> bool {
        self.buffers().is_some()
    }

    pub fn skip_symlinks(&self) -> bool {
        match self.as_inner().scope {
            SearchScope::Project { skip_symlinks } => skip_symlinks,
            SearchScope::OpenBuffers(_) => false,
        }
    }

    pub fn filters_path(&self) -> bool {
        !(self.files_to_exclude().sources().next().is_none()
            && self.files_to_include().sources().next().is_none())
    }

    pub fn match_full_paths(&self) -> bool {
        self.as_inner().match_full_paths
    }

    /// Check match full paths to determine whether you're required to pass a fully qualified
    /// project path (starts with a project root).
    pub fn match_path(&self, file_path: &RelPath) -> bool {
        let mut path = file_path.to_rel_path_buf();
        loop {
            if self.files_to_exclude().is_match(&path) {
                return false;
            } else if self.files_to_include().sources().next().is_none()
                || self.files_to_include().is_match(&path)
            {
                return true;
            } else if !path.pop() {
                return false;
            }
        }
    }
    pub fn as_inner(&self) -> &SearchInputs {
        match self {
            Self::Regex { inner, .. } | Self::Text { inner, .. } => inner,
        }
    }

    pub fn search_str(&self, text: &str) -> Vec<Range<usize>> {
        if self.as_str().is_empty() {
            return Vec::new();
        }

        let is_word_char = |c: char| c.is_alphanumeric() || c == '_';

        let mut matches = Vec::new();
        match self {
            Self::Text {
                search, whole_word, ..
            } => {
                for mat in search.find_iter(text.as_bytes()) {
                    if *whole_word {
                        let prev_char = text[..mat.start()].chars().last();
                        let next_char = text[mat.end()..].chars().next();
                        if prev_char.is_some_and(&is_word_char)
                            || next_char.is_some_and(&is_word_char)
                        {
                            continue;
                        }
                    }
                    matches.push(mat.start()..mat.end());
                }
            }
            Self::Regex { regex, .. } => {
                for mat in regex.find_iter(text).flatten() {
                    matches.push(mat.start()..mat.end());
                }
            }
        }
        matches
    }
}

/// Resolves the escape sequences supported in replacements and delimits capture references, so
/// that `Captures::expand` can use the result for every hit as is.
fn prepare_replacement_template(regex: &Regex, replacement: &str) -> String {
    static TEXT_REPLACEMENT_SPECIAL_CHARACTERS_REGEX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\\\\|\\n|\\t").unwrap());
    let replacement =
        TEXT_REPLACEMENT_SPECIAL_CHARACTERS_REGEX.replace_all(replacement, |c: &Captures<str>| {
            match c.get(0).unwrap().as_str() {
                r"\\" => "\\",
                r"\n" => "\n",
                r"\t" => "\t",
                x => unreachable!("Unexpected escape sequence: {}", x),
            }
        });
    delimit_capture_references(regex, &replacement).into_owned()
}

/// `fancy_regex` reads an unbraced capture reference up to the first character that is neither a
/// Unicode alphanumeric nor `_`, so `$1ème` refers to a group named `1ème` and expands to nothing.
/// Unless such a group exists, end the reference before its first non-ASCII character by rewriting
/// it as `${1}ème`. Every other reference is left for `fancy_regex` to interpret.
fn delimit_capture_references<'a>(regex: &Regex, replacement: &'a str) -> Cow<'a, str> {
    let mut delimited = String::new();
    let mut copied_len = 0;
    let mut search_start = 0;
    while let Some(offset) = replacement[search_start..].find('$') {
        let name_start = search_start + offset + 1;
        let rest = &replacement[name_start..];
        if rest.starts_with('$') {
            search_start = name_start + 1;
            continue;
        }
        let name_len = rest
            .find(|character: char| !(character.is_alphanumeric() || character == '_'))
            .unwrap_or(rest.len());
        let name_end = name_start + name_len;
        search_start = name_end;
        let name = &rest[..name_len];
        let ascii_len = name
            .find(|character: char| !character.is_ascii())
            .unwrap_or(name_len);
        if ascii_len == 0 || ascii_len == name_len {
            continue;
        }
        // `Expander::check` looks up a single name, whereas `Regex::capture_names` lists every
        // group. It allocates an error when the name is missing, so this must not run per hit.
        let reference = &replacement[name_start - 1..name_end];
        if Expander::default().check(reference, regex).is_ok() {
            continue;
        }
        let ascii_end = name_start + ascii_len;
        delimited.push_str(&replacement[copied_len..name_start]);
        delimited.push('{');
        delimited.push_str(&replacement[name_start..ascii_end]);
        delimited.push('}');
        copied_len = ascii_end;
    }
    if delimited.is_empty() {
        Cow::Borrowed(replacement)
    } else {
        delimited.push_str(&replacement[copied_len..]);
        Cow::Owned(delimited)
    }
}

async fn detect_single_line(
    search: &AhoCorasick,
    reader: &mut (dyn Read + Send),
) -> Result<Option<MatchPositionHint>> {
    const BLOCK_BYTES: usize = 64 * 1024;
    let batch_size = search.max_pattern_len().max(BLOCK_BYTES);
    let carry_len = search.max_pattern_len().saturating_sub(1).max(3);
    let mut block = vec![0; BLOCK_BYTES];
    let mut window = TextSearchWindow::default();
    loop {
        let batch_end = window.batch_start
            + if window.first_match.is_some() {
                BLOCK_BYTES
            } else {
                batch_size
            };
        let limit = (batch_end - window.bytes.len()).min(BLOCK_BYTES);
        let read_result = match reader.read(&mut block[..limit]) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result,
        };
        if let std::result::Result::Ok(read) = read_result {
            window.extend(&block[..read], batch_size + carry_len)?;
            if read > 0 && window.bytes.len() < batch_end {
                yield_now().await;
                continue;
            }
        }
        let line_end = window.find_matching_line_end(search);
        window.validate_prefix(line_end, read_result.is_err())?;
        if line_end.is_some() {
            return Ok(window.first_match);
        }
        if read_result? == 0 {
            if window.validated_len < window.bytes.len() {
                return Err(invalid_data());
            }
            return Ok(window.first_match);
        }
        window.retain_suffix(if window.first_match.is_some() {
            3
        } else {
            carry_len
        });
        yield_now().await;
    }
}

#[derive(Default)]
struct TextSearchWindow {
    bytes: Vec<u8>,
    batch_start: usize,
    validated_len: usize,
    lines_before_window: usize,
    first_match: Option<MatchPositionHint>,
}

impl TextSearchWindow {
    fn extend(&mut self, bytes: &[u8], max_capacity: usize) -> Result<()> {
        if self.bytes.len() + bytes.len() > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(self.bytes.len() + bytes.len())
                .min(max_capacity);
            self.bytes.try_reserve_exact(capacity - self.bytes.len())?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    fn find_matching_line_end(&mut self, search: &AhoCorasick) -> Option<usize> {
        let start = if self.first_match.is_some() {
            self.batch_start
        } else {
            let found = search.find(&self.bytes)?;
            let line = self.lines_before_window + count_newlines(&self.bytes[..found.start()]);
            self.first_match = Some(MatchPositionHint::Line(
                u32::try_from(line).unwrap_or(u32::MAX),
            ));
            found.end()
        };
        self.bytes[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map(|offset| start + offset + 1)
    }

    fn validate_prefix(&mut self, line_end: Option<usize>, read_failed: bool) -> Result<()> {
        let validation_end = line_end.unwrap_or_else(|| {
            if read_failed {
                self.bytes
                    .iter()
                    .rposition(|&byte| byte == b'\n')
                    .map_or(self.validated_len, |offset| {
                        (offset + 1).max(self.validated_len)
                    })
            } else {
                self.bytes.len()
            }
        });
        self.validated_len +=
            match std::str::from_utf8(&self.bytes[self.validated_len..validation_end]) {
                Err(error) if error.error_len().is_some() => return Err(invalid_data()),
                Err(error) => error.valid_up_to(),
                _ => validation_end - self.validated_len,
            };
        Ok(())
    }

    fn retain_suffix(&mut self, length: usize) {
        let consumed = self.bytes.len().saturating_sub(length);
        self.lines_before_window += count_newlines(&self.bytes[..consumed]);
        self.bytes.drain(..consumed);
        self.batch_start = self.bytes.len();
        self.validated_len -= consumed;
    }
}

async fn read_to_string(reader: &mut (dyn Read + Send)) -> Result<String> {
    const BLOCK_BYTES: usize = 64 * 1024;
    let mut bytes = Vec::new();
    loop {
        let bytes_read = (&mut *reader)
            .take(BLOCK_BYTES as u64)
            .read_to_end(&mut bytes)?;
        if bytes_read < BLOCK_BYTES {
            return String::from_utf8(bytes).map_err(|_| invalid_data());
        }
        yield_now().await;
    }
}

fn count_newlines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&byte| byte == b'\n').count()
}

fn invalid_data() -> anyhow::Error {
    anyhow::Error::from(io::Error::from(io::ErrorKind::InvalidData))
}

#[cfg(test)]
mod tests {
    use super::SearchQuery;
    use util::paths::PathMatcher;

    fn regex_query(pattern: &str, replacement: &str) -> SearchQuery {
        SearchQuery::regex(
            pattern,
            false,
            true,
            false,
            false,
            PathMatcher::default(),
            PathMatcher::default(),
            false,
            None,
        )
        .unwrap()
        .with_replacement(replacement.to_string())
    }

    fn replace_first_hit(pattern: &str, replacement: &str, line: &str) -> Option<String> {
        let query = regex_query(pattern, replacement);
        let hit = query.search_str(line).into_iter().next()?;
        let (_, replacement) = query.replacements_for(line, [hit]).pop()?;
        Some(replacement)
    }

    #[test]
    fn test_replacement_for_capture_reference_followed_by_non_ascii_text() {
        assert_eq!(
            replace_first_hit(r"(\d+)e", "$1ème", "2e étage").as_deref(),
            Some("2ème")
        );
        assert_eq!(
            replace_first_hit(r"(\d+)e", "${1}ème", "2e étage").as_deref(),
            Some("2ème")
        );
        assert_eq!(
            replace_first_hit(r"(?<number>\d+)e", "$numberème", "2e étage").as_deref(),
            Some("2ème")
        );
    }

    #[test]
    fn test_replacements_for_hits_that_differ_from_the_matches() {
        let text = "a1: b\na2: c\na3: b a4: b\na5: xbx\na6: b";
        // Nothing matches in the second hit, and the match at 16..17 is not among the hits. The
        // text around the match in the fourth hit was inserted after the search.
        let hits = [4..5, 10..11, 22..23, 28..31, 36..37];
        for pattern in [r"(?<=(\w\d): x?)b", r"(\w\d): x?\Kb"] {
            assert_eq!(
                regex_query(pattern, "$1").replacements_for(text, hits.clone()),
                [(4..5, "a1"), (22..23, "a4"), (29..30, "a5"), (36..37, "a6")]
                    .map(|(range, replacement)| (range, replacement.to_string())),
                "replacing {pattern:?}"
            );
        }
    }

    #[test]
    fn test_replacements_for_matches_that_depend_on_where_matching_started() {
        for (pattern, replacement, text, expected) in [
            (r"(\w*)\K\d", "$1", "ab12", "ab1"),
            (r"x|(?:\G(\w)|(\w))", "[$1|$2]", ",a", "[|a]"),
        ] {
            assert_eq!(
                replace_first_hit(pattern, replacement, text).as_deref(),
                Some(expected),
                "replacing {pattern:?} with {replacement:?} in {text:?}"
            );
        }
    }

    #[test]
    fn test_with_replacement_prepares_the_replacement_again() {
        let query = regex_query(r"(\d+)e", "$1ème");
        assert_eq!(query.replacement(), Some("$1ème"));
        assert_eq!(
            query.replacements_for("2e", [0..2]),
            [(0..2, "2ème".to_string())]
        );

        let query = query.with_replacement(r"$1è\t".to_string());
        assert_eq!(query.replacement(), Some(r"$1è\t"));
        assert_eq!(
            query.replacements_for("2e", [0..2]),
            [(0..2, "2è\t".to_string())]
        );
    }

    #[test]
    fn test_replacement_for_keeps_other_capture_reference_syntax() {
        for (pattern, replacement, line, expected) in [
            // Braced references look up a group by name before trying it as an index.
            (r"(?<2>a)b", "${2}", "ab", "a"),
            (r"(?<02>a)(b)", "${02}", "ab", "a"),
            // Braces around anything but a name are literal text.
            (r"(a)", "${x:-default}", "a", "${x:-default}"),
            (r"(a)", "${${${", "a", "${${${"),
            (r"(a)", "$$1ème", "a", "$1ème"),
            // An unbraced reference that names an existing group is used whole.
            (r"(?<1ème>a)(b)", "$1ème", "ab", "a"),
            (r"(?<aé>x)?(y)", "[$aé]", "y", "[]"),
            (r"(?<数>\d+)", "$数", "12", "12"),
            // ASCII word characters still extend an unbraced reference.
            (r"old_(\w+)", "$1_old", "old_name", ""),
            (r"old_(\w+)", "${1}_old", "old_name", "name_old"),
        ] {
            assert_eq!(
                replace_first_hit(pattern, replacement, line).as_deref(),
                Some(expected),
                "replacing {pattern:?} with {replacement:?} in {line:?}"
            );
        }
    }
}
