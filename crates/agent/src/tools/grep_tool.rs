use super::{LINE_TRUNCATION_MARKER, MAX_LINE_LEN, append_line_segment};
use crate::{AgentTool, ToolCallEventStream, ToolInput};
use acp_thread::MentionUri;
use agent_client_protocol::v2::schema as acp;
use anyhow::Result;
use futures::{FutureExt as _, StreamExt};
use gpui::{App, Entity, SharedString, Task};
use language::{OffsetRangeExt, ParseStatus, Point};
use project::{
    Project, ProjectPath, SearchResults, WorktreeSettings,
    search::{SearchQuery, SearchResult, SearchScope},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings;
use std::{cmp, fmt::Write, sync::Arc};
use util::RangeExt;
use util::markdown::{MarkdownCodeBlock, MarkdownInlineCode};
use util::paths::PathMatcher;

pub const fn default_max_ancestor_lines() -> u32 {
    10
}
pub const fn default_context_lines() -> u32 {
    2
}

/// Searches the contents of files in the project with a regular expression
///
/// - Prefer this tool to path search when searching for symbols in the project, because you won't need to guess what path it's in.
/// - Supports full regex syntax (eg. "log.*Error", "function\\s+\\w+", etc.)
/// - Use `include_pattern` to narrow the search. Below each project root, `grep` skips paths that Zed's latest scan identified as symlinks, even if they match the pattern.
/// - Never use this tool to search for paths. Only search file contents with this tool.
/// - Use this tool when you need to find files containing specific patterns
/// - Results are paginated with 20 matches per page. Use the optional 'offset' parameter to request subsequent pages.
/// - Lines longer than 2000 characters are truncated with `... (line truncated to 2000 chars)`.
/// - DO NOT use HTML entities solely to escape characters in the tool parameters.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
// Reject unknown fields so that a mistyped scoping parameter (e.g. `path`) fails loudly instead
// of being silently dropped, which would widen the search to the whole project.
#[serde(deny_unknown_fields)]
pub struct GrepToolInput {
    /// A regex pattern to search for in the entire project. Note that the regex will be parsed by the Rust `regex` crate.
    ///
    /// Do NOT specify a path here! This will only be matched against the code **content**.
    pub regex: String,
    /// A glob pattern for the paths of files to include in the search.
    /// Supports standard glob patterns like "**/*.rs" or "frontend/src/**/*.ts".
    /// If omitted, the search spans all project roots.
    /// To search a symlink target in the project, use its original path.
    ///
    /// The glob pattern is matched against the full path including the project root directory.
    ///
    /// <example>
    /// If the project has the following root directories:
    ///
    /// - /a/b/backend
    /// - /c/d/frontend
    ///
    /// Use "backend/**/*.rs" to search only Rust files in the backend root directory.
    /// Use "frontend/src/**/*.ts" to search TypeScript files only in the frontend root directory (sub-directory "src").
    /// Use "**/*.rs" to search Rust files across all root directories.
    /// </example>
    pub include_pattern: Option<String>,
    /// Optional starting position for paginated results (0-based).
    /// When not provided, starts from the beginning.
    #[serde(default)]
    pub offset: u32,
    /// Whether the regex is case-sensitive. Defaults to false (case-insensitive).
    #[serde(default)]
    pub case_sensitive: bool,
    /// The syntax-ancestor prefix includes its first line and up to this many following lines.
    /// Defaults to 10.
    /// 0 permits only the first line.
    /// If this prefix does not contain all matched lines, or no syntax ancestor is available, use context_lines instead.
    #[serde(default = "default_max_ancestor_lines")]
    pub max_ancestor_lines: u32,
    /// The number of lines to include before and after the matched lines in fallback context.
    /// Defaults to 2.
    /// Used only when no syntax ancestor is available or its capped prefix does not contain all matched lines.
    #[serde(default = "default_context_lines")]
    pub context_lines: u32,
}

impl GrepToolInput {
    /// Which page of search results this is.
    pub fn page(&self) -> u32 {
        1 + (self.offset / RESULTS_PER_PAGE)
    }
}

const RESULTS_PER_PAGE: u32 = 20;
/// Maximum total output bytes across all matches in a single page to prevent context window overflow.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Streams a grep match snippet directly from an iterator of string slices,
/// truncating any line longer than [`MAX_LINE_LEN`] characters with [`LINE_TRUNCATION_MARKER`].
fn format_snippet<'a>(chunks: impl IntoIterator<Item = &'a str>) -> String {
    let mut output = String::new();
    let mut current_line_chars = 0;
    let mut line_truncated = false;

    for chunk in chunks {
        let mut rest = chunk;
        while !rest.is_empty() {
            match rest.find('\n') {
                Some(nl) => {
                    let head = &rest[..nl];
                    let tail = &rest[nl + 1..];

                    append_line_segment(
                        &mut output,
                        head,
                        &mut current_line_chars,
                        &mut line_truncated,
                    );
                    output.push('\n');

                    current_line_chars = 0;
                    line_truncated = false;
                    rest = tail;
                }
                None => {
                    append_line_segment(
                        &mut output,
                        rest,
                        &mut current_line_chars,
                        &mut line_truncated,
                    );
                    break;
                }
            }
        }
    }

    output
}

pub struct GrepTool {
    project: Entity<Project>,
}

impl GrepTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { project }
    }
}

impl AgentTool for GrepTool {
    type Input = GrepToolInput;
    type Output = String;

    const NAME: &'static str = "grep";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Search
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input {
            Ok(input) => {
                let page = input.page();
                let regex_str = MarkdownInlineCode(&input.regex);
                let case_info = if input.case_sensitive {
                    " (case-sensitive)"
                } else {
                    ""
                };

                if page > 1 {
                    format!("Get page {page} of search results for regex {regex_str}{case_info}")
                } else {
                    format!("Search files for regex {regex_str}{case_info}")
                }
            }
            Err(_) => "Search with regex".into(),
        }
        .into()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let project = self.project.clone();
        cx.spawn(async move |cx|  {
            let input = input
                .recv()
                .await
                .map_err(|e| e.to_string())?;

            let results = cx.update(|cx| {
                let path_style = project.read(cx).path_style(cx);

                let include_matcher = PathMatcher::new(
                    input
                        .include_pattern
                        .as_ref()
                        .into_iter()
                        .collect::<Vec<_>>(),
                    path_style,
                )
                .map_err(|error| format!("invalid include glob pattern: {error}"))?;

                // Exclude global file_scan_exclusions and private_files settings
                let exclude_matcher = {
                    let global_settings = WorktreeSettings::get_global(cx);
                    let exclude_patterns = global_settings
                        .file_scan_exclusions
                        .sources()
                        .chain(global_settings.private_files.sources());

                    PathMatcher::new(exclude_patterns, path_style)
                        .map_err(|error| format!("invalid exclude pattern: {error}"))?
                };

                let query = SearchQuery::regex(
                    &input.regex,
                    false,
                    input.case_sensitive,
                    false,
                    false,
                    include_matcher,
                    exclude_matcher,
                    true, // Always match file include pattern against *full project paths* that start with a project root.
                    SearchScope::Project { skip_symlinks: true },
                )
                .map_err(|error| error.to_string())?;

                Ok::<_, String>(
                    project.update(cx, |project, cx| project.search(query, cx)),
                )
            })?;

            let project = project.downgrade();
            // Keep the search alive for the duration of result iteration. Dropping this task is the
            // cancellation mechanism; we intentionally do not detach it.
            let SearchResults {rx, ..}  = results;
            futures::pin_mut!(rx);

            let mut output = String::new();
            let mut content = Vec::new();
            let mut locations = Vec::new();
            let mut skips_remaining = input.offset;
            let mut matches_found = 0;
            let mut has_more_matches = false;
            let mut limit_reached = false;

            'outer: loop {
                let search_result = futures::select! {
                    result = rx.next().fuse() => result,
                    _ = event_stream.cancelled_by_user().fuse() => {
                        return Err("Search cancelled by user".to_string());
                    }
                };

                let (buffer, ranges) = match search_result {
                    Some(SearchResult::Buffer { buffer, ranges }) => (buffer, ranges),
                    Some(SearchResult::LimitReached) => {
                        limit_reached = true;
                        break;
                    }
                    Some(SearchResult::WaitingForScan | SearchResult::Searching) => continue,
                    None => break,
                };
                if ranges.is_empty() {
                    continue;
                }

                let (Some((path, project_path)), mut parse_status) =
                    buffer.read_with(cx, |buffer, cx| {
                        (
                            buffer.file().map(|file| {
                                (
                                    file.full_path(cx),
                                    ProjectPath {
                                        worktree_id: file.worktree_id(cx),
                                        path: file.path().clone(),
                                    },
                                )
                            }),
                            buffer.parse_status(),
                        )
                    })
                else {
                    continue;
                };

                // Check if this file should be excluded based on its worktree settings
                if cx.update(|cx| {
                    let worktree_settings = WorktreeSettings::get(Some((&project_path).into()), cx);
                    worktree_settings.is_path_excluded(&project_path.path)
                        || worktree_settings.is_path_private(&project_path.path)
                }) {
                    continue;
                }

                let abs_path = project
                    .read_with(cx, |project, cx| project.absolute_path(&project_path, cx))
                    .ok()
                    .flatten();

                while *parse_status.borrow() != ParseStatus::Idle {
                    parse_status.changed().await.map_err(|e| e.to_string())?;
                }

                let snapshot = buffer.read_with(cx, |buffer, _cx| buffer.snapshot());

                let mut ranges = ranges
                    .into_iter()
                    .map(|range| {
                        let matched = range.to_point(&snapshot);
                        let matched_end_line_len = snapshot.line_len(matched.end.row);
                        let full_lines = Point::new(matched.start.row, 0)..Point::new(matched.end.row, matched_end_line_len);
                        let symbols = snapshot.symbols_containing(matched.start, None);

                        if let Some(ancestor_node) = snapshot.syntax_ancestor(full_lines.clone()) {
                            let full_ancestor_range = ancestor_node.byte_range().to_point(&snapshot);
                            let end_row = full_ancestor_range.end.row.min(full_ancestor_range.start.row.saturating_add(input.max_ancestor_lines));
                            let end_col = snapshot.line_len(end_row);
                            let capped_ancestor_range = Point::new(full_ancestor_range.start.row, 0)..Point::new(end_row, end_col);

                            if capped_ancestor_range.contains_inclusive(&full_lines) {
                                return (capped_ancestor_range, Some(full_ancestor_range), symbols)
                            }
                        }

                        let mut matched = matched;
                        matched.start.column = 0;
                        matched.start.row =
                            matched.start.row.saturating_sub(input.context_lines);
                        matched.end.row = cmp::min(
                            snapshot.max_point().row,
                            matched.end.row.saturating_add(input.context_lines),
                        );
                        matched.end.column = snapshot.line_len(matched.end.row);

                        (matched, None, symbols)
                    })
                    .peekable();

                let mut file_header_written = false;

                while let Some((mut range, ancestor_range, parent_symbols)) = ranges.next(){
                    if skips_remaining > 0 {
                        skips_remaining -= 1;
                        continue;
                    }

                    // We'd already found a full page of matches, and we just found one more.
                    if matches_found >= RESULTS_PER_PAGE {
                        has_more_matches = true;
                        break 'outer;
                    }

                    while let Some((next_range, _, _)) = ranges.peek() {
                        if range.end.row >= next_range.start.row {
                            range.end = next_range.end;
                            ranges.next();
                        } else {
                            break;
                        }
                    }

                    if !file_header_written {
                        writeln!(output, "\n## Matches in {}", path.display())
                            .ok();
                        file_header_written = true;
                    }

                    let end_row = range.end.row;
                    output.push_str("\n### ");

                    for symbol in parent_symbols {
                        write!(output, "{} › ", symbol.text)
                            .ok();
                    }

                    let line_label = if range.start.row == end_row {
                        format!("L{}", range.start.row + 1)
                    } else {
                        format!("L{}-{}", range.start.row + 1, end_row + 1)
                    };
                    writeln!(output, "{line_label}").ok();

                    let snippet = format_snippet(snapshot.text_for_range(range.clone()));
                    output.push_str("```\n");
                    output.push_str(&snippet);
                    output.push_str("\n```\n");

                    if let Some(abs_path) = &abs_path {
                        let uri = MentionUri::Selection {
                            abs_path: Some(abs_path.clone()),
                            line_range: range.start.row..=end_row,
                            column: None,
                        };
                        content.push(acp::ToolCallContent::from(
                            acp::ContentBlock::ResourceLink(acp::ResourceLink::new(
                                format!("{}#{}", path.display(), line_label),
                                uri.to_uri().to_string(),
                            )),
                        ));
                        locations.push(
                            // ACP numbers lines from 1.
                            acp::ToolCallLocation::new(abs_path.clone())
                                .line(Some(range.start.row + 1)),
                        );
                    }
                    // Use a fence longer than any backtick run in the snippet so
                    // matches containing code fences don't break the rendering.
                    content.push(acp::ToolCallContent::from(
                        acp::ContentBlock::Text(acp::TextContent::new(
                            MarkdownCodeBlock {
                                tag: "",
                                text: &snippet,
                            }
                            .to_string(),
                        )),
                    ));

                    if let Some(ancestor_range) = ancestor_range
                        && end_row < ancestor_range.end.row {
                            let remaining_lines = ancestor_range.end.row - end_row;
                            writeln!(output, "\n{} lines remaining in ancestor node. Read the file to see all.", remaining_lines)
                                .ok();
                        }

                    matches_found += 1;

                    if output.len() >= MAX_OUTPUT_BYTES {
                        output.push_str("\n... [Output limit reached. Refine include_pattern or regex for more results]\n");
                        has_more_matches = true;
                        break 'outer;
                    }
                }
            }

            if !content.is_empty() {
                event_stream.update_fields(
                    |update| update
                        .content(content)
                        .locations(locations),
                );
            }

            if limit_reached {
                Ok(format!(
                    "Found {matches_found} matches, but the search limit was reached and later matches may be missing. Use a narrower regex or include_pattern to find them:\n{output}"
                ))
            } else if matches_found == 0 {
                Ok("No matches found".into())
            } else if has_more_matches {
                Ok(format!(
                    "Showing matches {}-{} (there were more matches found; use offset: {} to see next page):\n{output}",
                    input.offset + 1,
                    input.offset + matches_found,
                    input.offset + RESULTS_PER_PAGE,
                ))
            } else {
                Ok(format!("Found {matches_found} matches:\n{output}"))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::ToolCallEventStream;

    use super::*;
    use gpui::{TestAppContext, TestBackgroundExecutorExt as _, UpdateGlobal};
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::{SettingsStore, SplicingVec};
    use std::path::PathBuf;
    use unindent::Unindent;
    use util::path;

    #[gpui::test]
    async fn test_grep_tool_with_include_pattern(cx: &mut TestAppContext) {
        init_test(cx);
        cx.executor().allow_parking();

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            serde_json::json!({
                "src": {
                    "main.rs": "fn main() {\n    println!(\"Hello, world!\");\n}",
                    "utils": {
                        "helper.rs": "fn helper() {\n    println!(\"I'm a helper!\");\n}",
                    },
                },
                "tests": {
                    "test_main.rs": "fn test_main() {\n    assert!(true);\n}",
                }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        // Test with include pattern for Rust files inside the root of the project
        let input = GrepToolInput {
            regex: "println".to_string(),
            include_pattern: Some("root/**/*.rs".to_string()),
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        assert!(result.contains("main.rs"), "Should find matches in main.rs");
        assert!(
            result.contains("helper.rs"),
            "Should find matches in helper.rs"
        );
        assert!(
            !result.contains("test_main.rs"),
            "Should not include test_main.rs even though it's a .rs file (because it doesn't have the pattern)"
        );

        // Test with include pattern for src directory only
        let input = GrepToolInput {
            regex: "fn".to_string(),
            include_pattern: Some("root/**/src/**".to_string()),
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        assert!(
            result.contains("main.rs"),
            "Should find matches in src/main.rs"
        );
        assert!(
            result.contains("helper.rs"),
            "Should find matches in src/utils/helper.rs"
        );
        assert!(
            !result.contains("test_main.rs"),
            "Should not include test_main.rs as it's not in src directory"
        );

        // Test with empty include pattern (should default to all files)
        let input = GrepToolInput {
            regex: "fn".to_string(),
            include_pattern: None,
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        assert!(result.contains("main.rs"), "Should find matches in main.rs");
        assert!(
            result.contains("helper.rs"),
            "Should find matches in helper.rs"
        );
        assert!(
            result.contains("test_main.rs"),
            "Should include test_main.rs"
        );
    }

    #[gpui::test]
    async fn test_grep_tool_with_case_sensitivity(cx: &mut TestAppContext) {
        init_test(cx);
        cx.executor().allow_parking();

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            serde_json::json!({
                "case_test.txt": "This file has UPPERCASE and lowercase text.\nUPPERCASE patterns should match only with case_sensitive: true",
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        // Test case-insensitive search (default)
        let input = GrepToolInput {
            regex: "uppercase".to_string(),
            include_pattern: Some("**/*.txt".to_string()),
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        assert!(
            result.contains("UPPERCASE"),
            "Case-insensitive search should match uppercase"
        );

        // Test case-sensitive search
        let input = GrepToolInput {
            regex: "uppercase".to_string(),
            include_pattern: Some("**/*.txt".to_string()),
            offset: 0,
            case_sensitive: true,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        assert!(
            !result.contains("UPPERCASE"),
            "Case-sensitive search should not match uppercase"
        );

        // Test case-sensitive search
        let input = GrepToolInput {
            regex: "LOWERCASE".to_string(),
            include_pattern: Some("**/*.txt".to_string()),
            offset: 0,
            case_sensitive: true,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;

        assert!(
            !result.contains("lowercase"),
            "Case-sensitive search should match lowercase"
        );

        // Test case-sensitive search for lowercase pattern
        let input = GrepToolInput {
            regex: "lowercase".to_string(),
            include_pattern: Some("**/*.txt".to_string()),
            offset: 0,
            case_sensitive: true,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        assert!(
            result.contains("lowercase"),
            "Case-sensitive search should match lowercase text"
        );
    }

    // An unknown input field must not be dropped silently: a mistyped scoping parameter
    // (here `path`) would otherwise turn a scoped search into a project-wide one.
    #[gpui::test]
    async fn test_grep_tool_rejects_unknown_input_fields(cx: &mut TestAppContext) {
        init_test(cx);
        cx.executor().allow_parking();

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({ "notes.md": "section 1.11\n" }))
            .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let tool = Arc::new(GrepTool { project });
        let task = cx.update(|cx| {
            tool.run(
                ToolInput::ready(json!({
                    "regex": "1\\.11",
                    "path": "/root/notes.md",
                    "context_lines": 4,
                })),
                ToolCallEventStream::test().0,
                cx,
            )
        });

        let error = task
            .await
            .expect_err("grep input with unknown fields should be rejected");
        assert!(
            error.contains("unknown field `path`") && error.contains("include_pattern"),
            "unexpected error message: {error}"
        );
    }

    // The grep tool streams a clickable `file://` ResourceLink and a tool-call
    // location for every match so each result opens the file at the matched line
    // in the agent panel. The model-facing text output stays link-free.
    #[gpui::test]
    async fn test_grep_results_are_clickable_file_links(cx: &mut TestAppContext) {
        init_test(cx);
        cx.executor().allow_parking();

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "src": {
                    "alpha.txt": "the needle is in alpha",
                },
                "beta.txt": "the needle is in beta",
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let tool = Arc::new(GrepTool { project });
        let (event_stream, mut events) = ToolCallEventStream::test();
        let input = GrepToolInput {
            regex: "needle".to_string(),
            include_pattern: None,
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };
        let task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));
        let output = task.await.expect("grep tool should succeed");
        let update = events.expect_update_fields().await;

        // Model-facing output is unchanged: matches are rendered as markdown, but
        // the clickable `file://` URIs only live in the tool-call UI content.
        assert!(output.contains("## Matches in"));
        assert!(
            !output.contains("file://"),
            "model-facing output should not embed file:// links, got:\n{output}"
        );

        // Pull the ResourceLink blocks (the clickable links) out of the content.
        let content = update.content.take().expect("expected content blocks");
        let links = content
            .iter()
            .filter_map(|block| match block {
                acp::ToolCallContent::Content(inner) => match &inner.content {
                    acp::ContentBlock::ResourceLink(link) => Some(link),
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(links.len(), 2, "expected one resource link per match");

        let selection_uri = |abs_path: &str| {
            MentionUri::Selection {
                abs_path: Some(PathBuf::from(abs_path)),
                line_range: 0..=0,
                column: None,
            }
            .to_uri()
            .to_string()
        };

        let alpha_uri = selection_uri(path!("/root/src/alpha.txt"));
        assert!(
            links.iter().any(|link| {
                link.name.replace('\\', "/") == "root/src/alpha.txt#L1" && link.uri == alpha_uri
            }),
            "missing clickable link for alpha.txt, got: {links:?}"
        );

        let beta_uri = selection_uri(path!("/root/beta.txt"));
        assert!(
            links
                .iter()
                .any(|link| link.name.replace('\\', "/") == "root/beta.txt#L1"
                    && link.uri == beta_uri),
            "missing clickable link for beta.txt, got: {links:?}"
        );

        // Each match also reports a location so the panel can reveal the file at
        // the matched line, numbered from 1 as ACP numbers lines.
        let locations = update.locations.take().expect("expected locations");
        assert_eq!(locations.len(), 2);
        assert!(
            locations.iter().any(|location| {
                location.path.0.to_string_lossy().replace('\\', "/")
                    == path!("/root/src/alpha.txt").replace('\\', "/")
                    && location.line.map(std::num::NonZeroU32::get) == Some(1)
            }),
            "missing location for alpha.txt, got: {locations:?}"
        );
        assert!(
            locations.iter().any(|location| {
                location.path.0.to_string_lossy().replace('\\', "/")
                    == path!("/root/beta.txt").replace('\\', "/")
                    && location.line.map(std::num::NonZeroU32::get) == Some(1)
            }),
            "missing location for beta.txt, got: {locations:?}"
        );
    }

    // Snippets that themselves contain a ``` code fence (e.g. matches inside
    // markdown) must be wrapped in a longer fence so they don't break out of the
    // surrounding code block when rendered in the agent panel.
    #[gpui::test]
    async fn test_grep_snippet_fence_outlives_inner_backticks(cx: &mut TestAppContext) {
        init_test(cx);
        cx.executor().allow_parking();

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "doc.md": "before\n```\nNEEDLE inside fence\n```\nafter",
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let tool = Arc::new(GrepTool { project });
        let (event_stream, mut events) = ToolCallEventStream::test();
        let input = GrepToolInput {
            regex: "NEEDLE".to_string(),
            include_pattern: None,
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };
        let task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));
        task.await.expect("grep tool should succeed");
        let update = events.expect_update_fields().await;

        // Find the snippet text block emitted alongside the clickable link.
        let content = update.content.take().expect("expected content blocks");
        let snippet = content
            .iter()
            .find_map(|block| match block {
                acp::ToolCallContent::Content(inner) => match &inner.content {
                    acp::ContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                },
                _ => None,
            })
            .expect("expected a snippet text block in the tool-call content");

        // The snippet embeds a three-backtick fence, so the wrapping fence must be
        // at least four backticks long to avoid breaking out of the code block.
        assert!(
            snippet.contains("NEEDLE inside fence"),
            "snippet should contain the matched line, got:\n{snippet}"
        );
        assert!(
            snippet.starts_with("````\n"),
            "snippet should be wrapped in a fence longer than the inner ```, got:\n{snippet}"
        );
    }

    /// Helper function to set up a syntax test environment
    async fn setup_syntax_test(cx: &mut TestAppContext) -> Entity<Project> {
        use unindent::Unindent;
        init_test(cx);
        cx.executor().allow_parking();

        let fs = FakeFs::new(cx.executor());

        // Create test file with syntax structures
        fs.insert_tree(
            path!("/root"),
            serde_json::json!({
                "test_syntax.rs": r#"
                    fn top_level_function() {
                        println!("This is at the top level");
                    }

                    mod feature_module {
                        pub mod nested_module {
                            pub fn nested_function(
                                first_arg: String,
                                second_arg: i32,
                            ) {
                                println!("Function in nested module");
                                println!("{first_arg}");
                                println!("{second_arg}");
                            }
                        }
                    }

                    struct MyStruct {
                        field1: String,
                        field2: i32,
                    }

                    impl MyStruct {
                        fn method_with_block() {
                            let condition = true;
                            if condition {
                                println!("Inside if block");
                            }
                        }

                        fn long_function() {
                            println!("Line 1");
                            println!("Line 2");
                            println!("Line 3");
                            println!("Line 4");
                            println!("Line 5");
                            println!("Line 6");
                            println!("Line 7");
                            println!("Line 8");
                            println!("Line 9");
                            println!("Line 10");
                            println!("Line 11");
                            println!("Line 12");
                        }
                    }

                    trait Processor {
                        fn process(&self, input: &str) -> String;
                    }

                    impl Processor for MyStruct {
                        fn process(&self, input: &str) -> String {
                            format!("Processed: {}", input)
                        }
                    }
                "#.unindent().trim(),
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        project.update(cx, |project, _cx| {
            project.languages().add(language::rust_lang())
        });

        project
    }

    #[gpui::test]
    async fn test_grep_top_level_function(cx: &mut TestAppContext) {
        let project = setup_syntax_test(cx).await;

        // Test: Line at the top level of the file
        let input = GrepToolInput {
            regex: "This is at the top level".to_string(),
            include_pattern: Some("**/*.rs".to_string()),
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        let expected = r#"
            Found 1 matches:

            ## Matches in root/test_syntax.rs

            ### fn top_level_function › L1-3
            ```
            fn top_level_function() {
                println!("This is at the top level");
            }
            ```
            "#
        .unindent();
        assert_eq!(result, expected);
    }

    #[gpui::test]
    async fn test_grep_function_body(cx: &mut TestAppContext) {
        let project = setup_syntax_test(cx).await;

        // Test: Line inside a function body
        let input = GrepToolInput {
            regex: "Function in nested module".to_string(),
            include_pattern: Some("**/*.rs".to_string()),
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        let expected = r#"
            Found 1 matches:

            ## Matches in root/test_syntax.rs

            ### mod feature_module › pub mod nested_module › pub fn nested_function › L10-14
            ```
                    ) {
                        println!("Function in nested module");
                        println!("{first_arg}");
                        println!("{second_arg}");
                    }
            ```
            "#
        .unindent();
        assert_eq!(result, expected);
    }

    #[gpui::test]
    async fn test_grep_function_args_and_body(cx: &mut TestAppContext) {
        let project = setup_syntax_test(cx).await;

        // Test: Line with a function argument
        let input = GrepToolInput {
            regex: "second_arg".to_string(),
            include_pattern: Some("**/*.rs".to_string()),
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        let expected = r#"
            Found 1 matches:

            ## Matches in root/test_syntax.rs

            ### mod feature_module › pub mod nested_module › pub fn nested_function › L7-14
            ```
                    pub fn nested_function(
                        first_arg: String,
                        second_arg: i32,
                    ) {
                        println!("Function in nested module");
                        println!("{first_arg}");
                        println!("{second_arg}");
                    }
            ```
            "#
        .unindent();
        assert_eq!(result, expected);
    }

    #[gpui::test]
    async fn test_grep_if_block(cx: &mut TestAppContext) {
        use unindent::Unindent;
        let project = setup_syntax_test(cx).await;

        // Test: Line inside an if block
        let input = GrepToolInput {
            regex: "Inside if block".to_string(),
            include_pattern: Some("**/*.rs".to_string()),
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        let expected = r#"
            Found 1 matches:

            ## Matches in root/test_syntax.rs

            ### impl MyStruct › fn method_with_block › L26-28
            ```
                    if condition {
                        println!("Inside if block");
                    }
            ```
            "#
        .unindent();
        assert_eq!(result, expected);
    }

    #[gpui::test]
    async fn test_grep_long_function_top(cx: &mut TestAppContext) {
        use unindent::Unindent;
        let project = setup_syntax_test(cx).await;

        // Test: Line in the middle of a long function - should show message about remaining lines
        let input = GrepToolInput {
            regex: "Line 5".to_string(),
            include_pattern: Some("**/*.rs".to_string()),
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        let expected = r#"
            Found 1 matches:

            ## Matches in root/test_syntax.rs

            ### impl MyStruct › fn long_function › L31-41
            ```
                fn long_function() {
                    println!("Line 1");
                    println!("Line 2");
                    println!("Line 3");
                    println!("Line 4");
                    println!("Line 5");
                    println!("Line 6");
                    println!("Line 7");
                    println!("Line 8");
                    println!("Line 9");
                    println!("Line 10");
            ```

            3 lines remaining in ancestor node. Read the file to see all.
            "#
        .unindent();
        assert_eq!(result, expected);
    }

    #[gpui::test]
    async fn test_grep_long_function_bottom(cx: &mut TestAppContext) {
        use unindent::Unindent;
        let project = setup_syntax_test(cx).await;

        // Test: Line in the long function
        let input = GrepToolInput {
            regex: "Line 12".to_string(),
            include_pattern: Some("**/*.rs".to_string()),
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        let expected = r#"
            Found 1 matches:

            ## Matches in root/test_syntax.rs

            ### impl MyStruct › fn long_function › L41-45
            ```
                    println!("Line 10");
                    println!("Line 11");
                    println!("Line 12");
                }
            }
            ```
            "#
        .unindent();
        assert_eq!(result, expected);
    }

    #[gpui::test]
    async fn test_grep_context_options(cx: &mut TestAppContext) {
        init_test(cx);
        cx.executor().allow_parking();

        let text = "fn sample() {\n    needle();\n}";
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({ "main.rs": text }))
            .await;
        let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
        project.update(cx, |project, _cx| {
            project.languages().add(language::rust_lang())
        });

        for (regex, max_ancestor_lines, context_lines, line_label, snippet, remaining_lines) in [
            ("sample", 0, 1, "L1", "fn sample() {", Some(2)),
            (
                "sample",
                1,
                0,
                "L1-2",
                "fn sample() {\n    needle();",
                Some(1),
            ),
            (
                r"sample\(\) \{\n    needle",
                0,
                0,
                "L1-2",
                "fn sample() {\n    needle();",
                None,
            ),
            ("needle", 0, 0, "L2", "    needle();", None),
            ("needle", 0, 1, "L1-3", text, None),
            ("needle", u32::MAX, 0, "L1-3", text, None),
            ("needle", 0, u32::MAX, "L1-3", text, None),
        ] {
            let input = serde_json::from_value::<GrepToolInput>(json!({
                "regex": regex,
                "max_ancestor_lines": max_ancestor_lines,
                "context_lines": context_lines,
            }))
            .expect("valid grep input");
            let result = run_grep_tool(input, project.clone(), cx).await;
            let mut expected = format!(
                "Found 1 matches:\n\n## Matches in root/main.rs\n\n### fn sample › {line_label}\n```\n{snippet}\n```\n"
            );
            if let Some(remaining_lines) = remaining_lines {
                writeln!(
                    expected,
                    "\n{remaining_lines} lines remaining in ancestor node. Read the file to see all."
                )
                .expect("write to string");
            }
            assert_eq!(
                result, expected,
                "regex: {regex}, max_ancestor_lines: {max_ancestor_lines}, context_lines: {context_lines}"
            );
        }
    }

    #[gpui::test]
    async fn test_grep_reports_truncated_search(cx: &mut TestAppContext) {
        init_test(cx);
        cx.executor().allow_parking();

        let fs = FakeFs::new(cx.executor());
        let text = "x".repeat(10_001) + &"\n".repeat(6) + "TAIL x";
        fs.insert_tree(path!("/root"), json!({ "file.txt": text }))
            .await;
        let project = Project::test(fs, [path!("/root").as_ref()], cx).await;

        for (offset, expected_matches) in [(0, 1), (10_001, 0)] {
            let input = GrepToolInput {
                regex: "x".to_string(),
                include_pattern: None,
                offset,
                case_sensitive: false,
                max_ancestor_lines: default_max_ancestor_lines(),
                context_lines: default_context_lines(),
            };
            let result = run_grep_tool(input, project.clone(), cx).await;
            assert!(
                result.starts_with(&format!(
                    "Found {expected_matches} matches, but the search limit was reached"
                )),
                "offset {offset}: {}",
                result.lines().next().unwrap_or_default()
            );
        }
    }

    async fn run_grep_tool(
        input: GrepToolInput,
        project: Entity<Project>,
        cx: &mut TestAppContext,
    ) -> String {
        let tool = Arc::new(GrepTool { project });
        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(input),
                ToolCallEventStream::test().0,
                cx,
            )
        });

        match task.await {
            Ok(result) => {
                if cfg!(windows) {
                    result.replace("root\\", "root/")
                } else {
                    result
                }
            }
            Err(e) => panic!("Failed to run grep tool: {}", e),
        }
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    async fn setup_symlink_test(cx: &mut TestAppContext) -> Arc<GrepTool> {
        init_test(cx);
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.scan_symlinks =
                    Some(settings::ScanSymlinksSetting::Always);
            });
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "shared": {
                    "other.txt": "local needle in another worktree"
                },
                "project": { "docs": { "guide.txt": "local needle" } },
                "outside.txt": "needle\n".repeat(project::Search::MAX_SEARCH_RESULT_RANGES + 1)
            }),
        )
        .await;
        fs.insert_symlink(path!("/root/project/internal.txt"), "docs/guide.txt".into())
            .await;
        fs.insert_symlink(path!("/root/project/docs-link"), "docs".into())
            .await;
        fs.insert_symlink(path!("/root/project/shared-link"), "../shared".into())
            .await;
        fs.insert_symlink(
            path!("/root/project/cross.txt"),
            "../shared/other.txt".into(),
        )
        .await;
        fs.insert_symlink(path!("/root/project/external.txt"), "../outside.txt".into())
            .await;

        let project = Project::test(
            fs,
            [
                path!("/root/shared").as_ref(),
                path!("/root/project").as_ref(),
            ],
            cx,
        )
        .await;
        cx.run_until_parked();
        Arc::new(GrepTool::new(project))
    }

    #[gpui::test]
    async fn test_grep_searches_unsaved_edits_except_through_symlinks(cx: &mut TestAppContext) {
        let tool = setup_symlink_test(cx).await;
        let mut buffers = Vec::new();
        for path in [
            path!("/root/project/docs/guide.txt"),
            path!("/root/project/docs/new.txt"),
            path!("/root/project/docs-link/draft.txt"),
        ] {
            let buffer = tool
                .project
                .update(cx, |project, cx| project.open_local_buffer(path, cx))
                .await
                .expect("open file");
            buffer.update(cx, |buffer, cx| {
                buffer.edit([(0..0, "edited")], None, cx);
            });
            buffers.push(buffer);
        }

        let input = ToolInput::ready(json!({ "regex": "edited" }));
        let result = cx
            .update(|cx| tool.run(input, ToolCallEventStream::test().0, cx))
            .await
            .expect("search unsaved edits");
        assert_eq!(
            extract_paths_from_results(&result),
            [
                path!("project/docs/guide.txt"),
                path!("project/docs/new.txt")
            ]
        );
    }

    #[gpui::test]
    async fn test_grep_include_pattern_skips_symlinks(cx: &mut TestAppContext) {
        let tool = setup_symlink_test(cx).await;
        for pattern in [
            "project/missing.txt",
            "project/internal.txt",
            "project/docs-link/**",
            "project/shared-link/**",
            "project/cross.txt",
            "project/external.txt",
        ] {
            let (stream, mut events) = ToolCallEventStream::test();
            let input = ToolInput::ready(json!({
                "regex": "needle",
                "include_pattern": pattern
            }));
            let task = cx.update(|cx| tool.clone().run(input, stream, cx));

            assert!(
                events.next().await.is_none(),
                "unexpected event for {pattern}"
            );
            assert_eq!(task.await, Ok("No matches found".to_string()), "{pattern}");
        }
    }

    #[gpui::test]
    async fn test_grep_symlinks_do_not_consume_search_limits(cx: &mut TestAppContext) {
        let tool = setup_symlink_test(cx).await;
        for offset in [0, 1] {
            let search = |regex: &str| {
                ToolInput::ready(json!({
                    "regex": regex,
                    "offset": offset,
                }))
            };
            // Only "needle" also matches the external file, which exceeds the search limit.
            let (stream, mut events) = ToolCallEventStream::test();
            let expected = cx
                .update(|cx| tool.clone().run(search("local"), stream, cx))
                .await
                .expect("local search");
            let expected_update = events.expect_update_fields().await;
            assert!(expected.starts_with(&format!("Found {} matches:", 2 - offset)));

            let (stream, mut events) = ToolCallEventStream::test();
            let output = cx
                .update(|cx| tool.clone().run(search("needle"), stream, cx))
                .await
                .expect("project search");
            assert_eq!(output, expected);
            assert_eq!(events.expect_update_fields().await, expected_update);
            assert!(events.next().await.is_none());
        }
    }

    #[gpui::test]
    async fn test_grep_security_boundaries(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        fs.insert_tree(
            path!("/"),
            json!({
                "project_root": {
                    "allowed_file.rs": "fn main() { println!(\"This file is in the project\"); }",
                    ".mysecrets": "SECRET_KEY=abc123\nfn secret() { /* private */ }",
                    ".secretdir": {
                        "config": "fn special_configuration() { /* excluded */ }"
                    },
                    ".mymetadata": "fn custom_metadata() { /* excluded */ }",
                    "subdir": {
                        "normal_file.rs": "fn normal_file_content() { /* Normal */ }",
                        "special.privatekey": "fn private_key_content() { /* private */ }",
                        "data.mysensitive": "fn sensitive_data() { /* private */ }"
                    }
                },
                "outside_project": {
                    "sensitive_file.rs": "fn outside_function() { /* This file is outside the project */ }"
                }
            }),
        )
        .await;

        cx.update(|cx| {
            use gpui::UpdateGlobal;
            use settings::SettingsStore;
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.file_scan_exclusions = Some(SplicingVec::from(vec![
                        "**/.secretdir".to_string(),
                        "**/.mymetadata".to_string(),
                    ]));
                    settings.project.worktree.private_files = Some(
                        vec![
                            "**/.mysecrets".to_string(),
                            "**/*.privatekey".to_string(),
                            "**/*.mysensitive".to_string(),
                        ]
                        .into(),
                    );
                });
            });
        });

        let project = Project::test(fs.clone(), [path!("/project_root").as_ref()], cx).await;

        // Searching for files outside the project worktree should return no results
        let result = run_grep_tool(
            GrepToolInput {
                regex: "outside_function".to_string(),
                include_pattern: None,
                offset: 0,
                case_sensitive: false,
                max_ancestor_lines: default_max_ancestor_lines(),
                context_lines: default_context_lines(),
            },
            project.clone(),
            cx,
        )
        .await;
        let paths = extract_paths_from_results(&result);
        assert!(
            paths.is_empty(),
            "grep_tool should not find files outside the project worktree"
        );

        // Searching within the project should succeed
        let result = run_grep_tool(
            GrepToolInput {
                regex: "main".to_string(),
                include_pattern: None,
                offset: 0,
                case_sensitive: false,
                max_ancestor_lines: default_max_ancestor_lines(),
                context_lines: default_context_lines(),
            },
            project.clone(),
            cx,
        )
        .await;
        let paths = extract_paths_from_results(&result);
        assert!(
            paths.iter().any(|p| p.contains("allowed_file.rs")),
            "grep_tool should be able to search files inside worktrees"
        );

        // Searching files that match file_scan_exclusions should return no results
        let result = run_grep_tool(
            GrepToolInput {
                regex: "special_configuration".to_string(),
                include_pattern: None,
                offset: 0,
                case_sensitive: false,
                max_ancestor_lines: default_max_ancestor_lines(),
                context_lines: default_context_lines(),
            },
            project.clone(),
            cx,
        )
        .await;
        let paths = extract_paths_from_results(&result);
        assert!(
            paths.is_empty(),
            "grep_tool should not search files in .secretdir (file_scan_exclusions)"
        );

        let result = run_grep_tool(
            GrepToolInput {
                regex: "custom_metadata".to_string(),
                include_pattern: None,
                offset: 0,
                case_sensitive: false,
                max_ancestor_lines: default_max_ancestor_lines(),
                context_lines: default_context_lines(),
            },
            project.clone(),
            cx,
        )
        .await;
        let paths = extract_paths_from_results(&result);
        assert!(
            paths.is_empty(),
            "grep_tool should not search .mymetadata files (file_scan_exclusions)"
        );

        // Searching private files should return no results
        let result = run_grep_tool(
            GrepToolInput {
                regex: "SECRET_KEY".to_string(),
                include_pattern: None,
                offset: 0,
                case_sensitive: false,
                max_ancestor_lines: default_max_ancestor_lines(),
                context_lines: default_context_lines(),
            },
            project.clone(),
            cx,
        )
        .await;
        let paths = extract_paths_from_results(&result);
        assert!(
            paths.is_empty(),
            "grep_tool should not search .mysecrets (private_files)"
        );

        let result = run_grep_tool(
            GrepToolInput {
                regex: "private_key_content".to_string(),
                include_pattern: None,
                offset: 0,
                case_sensitive: false,
                max_ancestor_lines: default_max_ancestor_lines(),
                context_lines: default_context_lines(),
            },
            project.clone(),
            cx,
        )
        .await;
        let paths = extract_paths_from_results(&result);

        assert!(
            paths.is_empty(),
            "grep_tool should not search .privatekey files (private_files)"
        );

        let result = run_grep_tool(
            GrepToolInput {
                regex: "sensitive_data".to_string(),
                include_pattern: None,
                offset: 0,
                case_sensitive: false,
                max_ancestor_lines: default_max_ancestor_lines(),
                context_lines: default_context_lines(),
            },
            project.clone(),
            cx,
        )
        .await;
        let paths = extract_paths_from_results(&result);
        assert!(
            paths.is_empty(),
            "grep_tool should not search .mysensitive files (private_files)"
        );

        // Searching a normal file should still work, even with private_files configured
        let result = run_grep_tool(
            GrepToolInput {
                regex: "normal_file_content".to_string(),
                include_pattern: None,
                offset: 0,
                case_sensitive: false,
                max_ancestor_lines: default_max_ancestor_lines(),
                context_lines: default_context_lines(),
            },
            project.clone(),
            cx,
        )
        .await;
        let paths = extract_paths_from_results(&result);
        assert!(
            paths.iter().any(|p| p.contains("normal_file.rs")),
            "Should be able to search normal files"
        );

        // Path traversal attempts with .. in include_pattern should not escape project
        let result = run_grep_tool(
            GrepToolInput {
                regex: "outside_function".to_string(),
                include_pattern: Some("../outside_project/**/*.rs".to_string()),
                offset: 0,
                case_sensitive: false,
                max_ancestor_lines: default_max_ancestor_lines(),
                context_lines: default_context_lines(),
            },
            project.clone(),
            cx,
        )
        .await;
        let paths = extract_paths_from_results(&result);
        assert!(
            paths.is_empty(),
            "grep_tool should not allow escaping project boundaries with relative paths"
        );
    }

    #[gpui::test]
    async fn test_grep_with_multiple_worktree_settings(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        // Create first worktree with its own private files
        fs.insert_tree(
            path!("/worktree1"),
            json!({
                ".zed": {
                    "settings.json": r#"{
                        "file_scan_exclusions": ["**/fixture.*"],
                        "private_files": ["**/secret.rs"]
                    }"#
                },
                "src": {
                    "main.rs": "fn main() { let secret_key = \"hidden\"; }",
                    "secret.rs": "const API_KEY: &str = \"secret_value\";",
                    "utils.rs": "pub fn get_config() -> String { \"config\".to_string() }"
                },
                "tests": {
                    "test.rs": "fn test_secret() { assert!(true); }",
                    "fixture.sql": "SELECT * FROM secret_table;"
                }
            }),
        )
        .await;

        // Create second worktree with different private files
        fs.insert_tree(
            path!("/worktree2"),
            json!({
                ".zed": {
                    "settings.json": r#"{
                        "file_scan_exclusions": ["**/internal.*"],
                        "private_files": ["**/private.js", "**/data.json"]
                    }"#
                },
                "lib": {
                    "public.js": "export function getSecret() { return 'public'; }",
                    "private.js": "const SECRET_KEY = \"private_value\";",
                    "data.json": "{\"secret_data\": \"hidden\"}"
                },
                "docs": {
                    "README.md": "# Documentation with secret info",
                    "internal.md": "Internal secret documentation"
                }
            }),
        )
        .await;

        // Set global settings
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.file_scan_exclusions = Some(SplicingVec::from(vec![
                        "**/.git".to_string(),
                        "**/node_modules".to_string(),
                    ]));
                    settings.project.worktree.private_files =
                        Some(vec!["**/.env".to_string()].into());
                });
            });
        });

        let project = Project::test(
            fs.clone(),
            [path!("/worktree1").as_ref(), path!("/worktree2").as_ref()],
            cx,
        )
        .await;

        // Wait for worktrees to be fully scanned
        cx.run_until_parked();

        // Search for "secret" - should exclude files based on worktree-specific settings
        let result = run_grep_tool(
            GrepToolInput {
                regex: "secret".to_string(),
                include_pattern: None,
                offset: 0,
                case_sensitive: false,
                max_ancestor_lines: default_max_ancestor_lines(),
                context_lines: default_context_lines(),
            },
            project.clone(),
            cx,
        )
        .await;
        let paths = extract_paths_from_results(&result);

        // Should find matches in non-private files
        assert!(
            paths.iter().any(|p| p.contains("main.rs")),
            "Should find 'secret' in worktree1/src/main.rs"
        );
        assert!(
            paths.iter().any(|p| p.contains("test.rs")),
            "Should find 'secret' in worktree1/tests/test.rs"
        );
        assert!(
            paths.iter().any(|p| p.contains("public.js")),
            "Should find 'secret' in worktree2/lib/public.js"
        );
        assert!(
            paths.iter().any(|p| p.contains("README.md")),
            "Should find 'secret' in worktree2/docs/README.md"
        );

        // Should NOT find matches in private/excluded files based on worktree settings
        assert!(
            !paths.iter().any(|p| p.contains("secret.rs")),
            "Should not search in worktree1/src/secret.rs (local private_files)"
        );
        assert!(
            !paths.iter().any(|p| p.contains("fixture.sql")),
            "Should not search in worktree1/tests/fixture.sql (local file_scan_exclusions)"
        );
        assert!(
            !paths.iter().any(|p| p.contains("private.js")),
            "Should not search in worktree2/lib/private.js (local private_files)"
        );
        assert!(
            !paths.iter().any(|p| p.contains("data.json")),
            "Should not search in worktree2/lib/data.json (local private_files)"
        );
        assert!(
            !paths.iter().any(|p| p.contains("internal.md")),
            "Should not search in worktree2/docs/internal.md (local file_scan_exclusions)"
        );

        // Test with `include_pattern` specific to one worktree
        let result = run_grep_tool(
            GrepToolInput {
                regex: "secret".to_string(),
                include_pattern: Some("worktree1/**/*.rs".to_string()),
                offset: 0,
                case_sensitive: false,
                max_ancestor_lines: default_max_ancestor_lines(),
                context_lines: default_context_lines(),
            },
            project.clone(),
            cx,
        )
        .await;

        let paths = extract_paths_from_results(&result);

        // Should only find matches in worktree1 *.rs files (excluding private ones)
        assert!(
            paths.iter().any(|p| p.contains("main.rs")),
            "Should find match in worktree1/src/main.rs"
        );
        assert!(
            paths.iter().any(|p| p.contains("test.rs")),
            "Should find match in worktree1/tests/test.rs"
        );
        assert!(
            !paths.iter().any(|p| p.contains("secret.rs")),
            "Should not find match in excluded worktree1/src/secret.rs"
        );
        assert!(
            paths.iter().all(|p| !p.contains("worktree2")),
            "Should not find any matches in worktree2"
        );
    }

    #[test]
    fn test_format_snippet_keeps_short_lines() {
        assert_eq!(
            format_snippet(["first line\nsecond line"]),
            "first line\nsecond line"
        );
    }

    #[test]
    fn test_format_snippet_truncates_long_line() {
        let long_line = format!("prefix {}\nsuffix", "a".repeat(2500));
        assert_eq!(
            format_snippet([long_line.as_str()]),
            format!(
                "prefix {}{}\nsuffix",
                "a".repeat(MAX_LINE_LEN - "prefix ".len()),
                LINE_TRUNCATION_MARKER
            )
        );
    }

    #[test]
    fn test_format_snippet_truncates_line_across_chunks() {
        let chunk = "b".repeat(1200);
        assert_eq!(
            format_snippet([chunk.as_str(), chunk.as_str(), "\ntail"]),
            format!(
                "{}{}\ntail",
                "b".repeat(MAX_LINE_LEN),
                LINE_TRUNCATION_MARKER
            )
        );
    }

    #[test]
    fn test_format_snippet_counts_chars_not_bytes() {
        let exact_line = "あ".repeat(MAX_LINE_LEN);
        assert_eq!(format_snippet([exact_line.as_str()]), exact_line);

        let long_line = "あ".repeat(MAX_LINE_LEN + 10);
        assert_eq!(
            format_snippet([long_line.as_str()]),
            format!("{}{}", "あ".repeat(MAX_LINE_LEN), LINE_TRUNCATION_MARKER)
        );
    }

    #[gpui::test]
    async fn test_grep_tool_truncates_long_lines(cx: &mut TestAppContext) {
        init_test(cx);
        cx.executor().allow_parking();

        let fs = FakeFs::new(cx.executor());
        let long_line = format!("prefix needle {}", "x".repeat(2500));
        fs.insert_tree(
            path!("/root"),
            serde_json::json!({
                "minified.js": long_line,
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let input = GrepToolInput {
            regex: "needle".to_string(),
            include_pattern: None,
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        assert!(
            result.contains("prefix needle"),
            "Should contain match prefix"
        );
        assert!(
            result.contains(LINE_TRUNCATION_MARKER),
            "Should contain truncation notice"
        );
        assert!(
            !result.contains(&"x".repeat(2500)),
            "Output should not contain untruncated line"
        );
    }

    #[gpui::test]
    async fn test_grep_tool_caps_output_bytes(cx: &mut TestAppContext) {
        init_test(cx);
        cx.executor().allow_parking();

        let fs = FakeFs::new(cx.executor());
        let mut sections = Vec::new();
        for i in 0..20 {
            sections.push(format!(
                "match {i} needle {}\n{}\n{}\n{}\n\n\n",
                "a".repeat(1500),
                "b".repeat(1500),
                "c".repeat(1500),
                "d".repeat(1500),
            ));
        }
        fs.insert_tree(
            path!("/root"),
            serde_json::json!({
                "large.txt": sections.join("\n"),
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let input = GrepToolInput {
            regex: "needle".to_string(),
            include_pattern: None,
            offset: 0,
            case_sensitive: false,
            max_ancestor_lines: default_max_ancestor_lines(),
            context_lines: default_context_lines(),
        };

        let result = run_grep_tool(input, project.clone(), cx).await;
        assert!(
            result.contains("Output limit reached"),
            "Should contain output limit notice, got: {result}"
        );
        assert!(
            result.len() <= MAX_OUTPUT_BYTES + 8192,
            "Output size should be capped near MAX_OUTPUT_BYTES, got {}",
            result.len()
        );
    }

    // Helper function to extract file paths from grep results
    fn extract_paths_from_results(results: &str) -> Vec<String> {
        results
            .lines()
            .filter_map(|line| line.strip_prefix("## Matches in "))
            .map(|path| path.trim().to_string())
            .collect()
    }
}
