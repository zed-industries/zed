use std::ops::Range;

use collections::HashMap;

use gpui::{
    App, FontStyle, FontWeight, StrikethroughStyle, TextAlign, TextStyleRefinement, UnderlineStyle,
};
use pulldown_cmark::Alignment;
use ui::prelude::*;

use crate::html::html_parser::{
    HtmlHighlightStyle, HtmlImage, HtmlParagraph, HtmlParagraphChunk, ParsedHtmlBlock,
    ParsedHtmlElement, ParsedHtmlList, ParsedHtmlListItemType, ParsedHtmlTable,
    ParsedHtmlTablePart, ParsedHtmlTableRow, ParsedHtmlText,
};
use crate::{MarkdownElement, MarkdownElementBuilder};

pub(crate) struct HtmlSourceAllocator {
    source_range: Range<usize>,
    next_source_index: usize,
    /// The renderer draws a table's caption and header rows first, wherever they are in the
    /// source, so a table's text is allocated in source order before it's drawn, keyed by the
    /// address of each piece of text.
    preallocated: HashMap<usize, Range<usize>>,
    /// Where each `>`, `-->` and whitespace run in the block is, found once so that matching text
    /// at many offsets doesn't rescan the rest of the block for them.
    tag_ends: Vec<usize>,
    comment_ends: Vec<usize>,
    whitespace_runs: Vec<Range<usize>>,
}

impl HtmlSourceAllocator {
    pub(crate) fn new(source: &str, source_range: Range<usize>) -> Self {
        let block = source.get(source_range.clone()).unwrap_or_default();
        let absolute = |(index, _)| source_range.start + index;
        let mut whitespace_runs: Vec<Range<usize>> = Vec::new();
        for (index, character) in block.char_indices() {
            if !character.is_whitespace() {
                continue;
            }
            let start = source_range.start + index;
            let end = start + character.len_utf8();
            match whitespace_runs.last_mut() {
                Some(run) if run.end == start => run.end = end,
                _ => whitespace_runs.push(start..end),
            }
        }
        Self {
            next_source_index: source_range.start,
            preallocated: HashMap::default(),
            tag_ends: block.match_indices('>').map(absolute).collect(),
            comment_ends: block.match_indices("-->").map(absolute).collect(),
            whitespace_runs,
            source_range,
        }
    }

    fn tag_len(&self, source: &str, index: usize) -> Option<usize> {
        let terminator = crate::tag_terminator(source.get(index..)?)?;
        let ends = if terminator == ">" {
            &self.tag_ends
        } else {
            &self.comment_ends
        };
        let end = ends.get(ends.partition_point(|&end| end < index))?;
        Some(end + terminator.len() - index)
    }

    fn whitespace_len(&self, index: usize) -> usize {
        let runs = &self.whitespace_runs;
        match runs.get(runs.partition_point(|run| run.end <= index)) {
            Some(run) if run.start <= index => run.end - index,
            _ => 0,
        }
    }

    /// Maps `text` to where it appears next in `source`, outside tags. The HTML parser has no
    /// source positions, so text that can't be found gets the next `text.len()` bytes.
    pub(crate) fn allocate(&mut self, source: &str, text: &str) -> Range<usize> {
        if let Some(range) = self.preallocated.remove(&(text.as_ptr() as usize)) {
            return range;
        }
        let range = self.find(source, text).unwrap_or_else(|| {
            let start = self.next_source_index;
            let end = (start + text.len()).min(self.source_range.end);
            start..source.floor_char_boundary(end).max(start)
        });
        self.next_source_index = range.end;
        range
    }

    fn preallocate(&mut self, source: &str, paragraph: &HtmlParagraph) {
        for chunk in paragraph {
            if let HtmlParagraphChunk::Text(text) = chunk {
                for (_, piece) in html_text_pieces(text) {
                    let range = self.allocate(source, piece);
                    self.preallocated.insert(piece.as_ptr() as usize, range);
                }
            }
        }
    }

    fn find(&self, source: &str, text: &str) -> Option<Range<usize>> {
        // Bounded so that text that never matches doesn't rescan the rest of a large block.
        const MAX_SKIPPED_SOURCE_LEN: usize = 1024;
        // Each skipped offset starts another match, so their total work is bounded too.
        let mut work_budget = 4 * (text.len() + MAX_SKIPPED_SOURCE_LEN);
        let mut start = self.next_source_index;
        while start <= self.next_source_index + MAX_SKIPPED_SOURCE_LEN {
            if let Some(len) = self.source_len_of_text(source, start, text, &mut work_budget) {
                return Some(start..start + len);
            }
            if work_budget == 0 {
                return None;
            }
            let remaining = source.get(start..self.source_range.end)?;
            start += self
                .tag_len(source, start)
                .or_else(|| Some(remaining.chars().next()?.len_utf8()))?;
        }
        None
    }

    /// The length of the source from `start` that renders as `text`: tags render as nothing
    /// (checked first, since text can contain a decoded `<`), a run of whitespace as one space or
    /// nothing, and a character reference as the text it decodes to.
    fn source_len_of_text(
        &self,
        source: &str,
        start: usize,
        text: &str,
        work_budget: &mut usize,
    ) -> Option<usize> {
        let mut source_index = start;
        let mut text_offset = 0;
        let mut previous_was_whitespace = false;
        while let Some(remaining_text) = text.get(text_offset..).filter(|text| !text.is_empty()) {
            let character = remaining_text.chars().next()?;
            loop {
                *work_budget = work_budget.checked_sub(1)?;
                let remaining_source = source.get(source_index..self.source_range.end)?;
                if let Some(tag_len) = self.tag_len(source, source_index) {
                    source_index += tag_len;
                    continue;
                }
                if let Some((reference_len, decoded_len)) =
                    crate::decoded_reference_len(remaining_source, remaining_text, true)
                {
                    source_index += reference_len;
                    text_offset += decoded_len;
                    break;
                }
                let whitespace_len = self.whitespace_len(source_index);
                if character.is_whitespace() && (whitespace_len > 0 || previous_was_whitespace) {
                    source_index += whitespace_len;
                    text_offset += character.len_utf8();
                    break;
                }
                if !character.is_whitespace() && remaining_source.starts_with(character) {
                    source_index += character.len_utf8();
                    text_offset += character.len_utf8();
                    break;
                }
                // The HTML minifier collapses or drops whitespace around tags.
                if whitespace_len == 0 {
                    return None;
                }
                source_index += whitespace_len;
            }
            previous_was_whitespace = character.is_whitespace();
        }
        Some(source_index - start)
    }
}

/// The pieces `text` is drawn in, split where its highlights and links start and end.
fn html_text_pieces(text: &ParsedHtmlText) -> Vec<(Range<usize>, &str)> {
    let contents = text.contents.as_ref();
    let mut boundaries = vec![0, contents.len()];
    for (range, _) in &text.highlights {
        boundaries.push(range.start);
        boundaries.push(range.end);
    }
    for (range, _) in &text.links {
        boundaries.push(range.start);
        boundaries.push(range.end);
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
        .array_windows::<2>()
        .filter_map(|&[start, end]| Some((start..end, contents.get(start..end)?)))
        .filter(|(_, piece)| !piece.is_empty())
        .collect()
}

impl MarkdownElement {
    pub(crate) fn render_html_block(
        &self,
        block: &ParsedHtmlBlock,
        builder: &mut MarkdownElementBuilder,
        markdown_end: usize,
        cx: &mut App,
    ) {
        let mut source_allocator =
            HtmlSourceAllocator::new(&builder.source, block.source_range.clone());
        builder.rendering_html_block = true;
        self.render_html_elements(
            &block.children,
            &mut source_allocator,
            builder,
            markdown_end,
            cx,
        );
        builder.rendering_html_block = false;
    }

    fn render_html_elements(
        &self,
        elements: &[ParsedHtmlElement],
        source_allocator: &mut HtmlSourceAllocator,
        builder: &mut MarkdownElementBuilder,
        markdown_end: usize,
        cx: &mut App,
    ) {
        for element in elements {
            self.render_html_element(element, source_allocator, builder, markdown_end, cx);
        }
    }

    fn render_html_element(
        &self,
        element: &ParsedHtmlElement,
        source_allocator: &mut HtmlSourceAllocator,
        builder: &mut MarkdownElementBuilder,
        markdown_end: usize,
        cx: &mut App,
    ) {
        let Some(source_range) = element.source_range() else {
            return;
        };

        match element {
            ParsedHtmlElement::Paragraph(paragraph) => {
                self.push_markdown_paragraph(
                    builder,
                    &source_range,
                    markdown_end,
                    paragraph.text_align,
                );
                self.render_html_paragraph(
                    &paragraph.contents,
                    source_allocator,
                    builder,
                    cx,
                    markdown_end,
                );
                self.pop_markdown_paragraph(builder);
            }
            ParsedHtmlElement::Heading(heading) => {
                self.push_markdown_heading(
                    builder,
                    heading.level,
                    &heading.source_range,
                    markdown_end,
                    heading.text_align,
                );
                self.render_html_paragraph(
                    &heading.contents,
                    source_allocator,
                    builder,
                    cx,
                    markdown_end,
                );
                self.pop_markdown_heading(builder);
            }
            ParsedHtmlElement::List(list) => {
                self.render_html_list(list, source_allocator, builder, markdown_end, cx);
            }
            ParsedHtmlElement::BlockQuote(block_quote) => {
                self.push_markdown_block_quote(
                    builder,
                    None,
                    &block_quote.source_range,
                    markdown_end,
                );
                self.render_html_elements(
                    &block_quote.children,
                    source_allocator,
                    builder,
                    markdown_end,
                    cx,
                );
                self.pop_markdown_block_quote(builder);
            }
            ParsedHtmlElement::Table(table) => {
                self.render_html_table(table, source_allocator, builder, markdown_end, cx);
            }
            ParsedHtmlElement::Image(image) => {
                self.render_html_image(image, builder, cx);
            }
        }
    }

    fn render_html_list(
        &self,
        list: &ParsedHtmlList,
        source_allocator: &mut HtmlSourceAllocator,
        builder: &mut MarkdownElementBuilder,
        markdown_end: usize,
        cx: &mut App,
    ) {
        builder.push_div(div().pl_2p5(), &list.source_range, markdown_end);

        for list_item in &list.items {
            let bullet = match list_item.item_type {
                ParsedHtmlListItemType::Ordered(order) => html_list_item_prefix(
                    order as usize,
                    list.ordered,
                    list.depth.saturating_sub(1) as usize,
                ),
                ParsedHtmlListItemType::Unordered => {
                    html_list_item_prefix(1, false, list.depth.saturating_sub(1) as usize)
                }
            };

            self.push_markdown_list_item(
                builder,
                div().child(bullet).into_any_element(),
                &list_item.source_range,
                markdown_end,
            );
            self.render_html_elements(
                &list_item.content,
                source_allocator,
                builder,
                markdown_end,
                cx,
            );
            self.pop_markdown_list_item(builder);
        }

        builder.pop_div();
    }

    fn render_html_table(
        &self,
        table: &ParsedHtmlTable,
        source_allocator: &mut HtmlSourceAllocator,
        builder: &mut MarkdownElementBuilder,
        markdown_end: usize,
        cx: &mut App,
    ) {
        for part in &table.parts_in_source_order {
            let row = match part {
                ParsedHtmlTablePart::Caption => {
                    if let Some(caption) = &table.caption {
                        source_allocator.preallocate(&builder.source, caption);
                    }
                    continue;
                }
                ParsedHtmlTablePart::HeaderRow(index) => table.header.get(*index),
                ParsedHtmlTablePart::BodyRow(index) => table.body.get(*index),
            };
            for cell in row.into_iter().flat_map(|row| &row.columns) {
                source_allocator.preallocate(&builder.source, &cell.children);
            }
        }

        if let Some(caption) = &table.caption {
            builder.push_div(
                div().when(!self.style.height_is_multiple_of_line_height, |el| {
                    el.mb_2().line_height(rems(1.3))
                }),
                &table.source_range,
                markdown_end,
            );
            self.render_html_paragraph(caption, source_allocator, builder, cx, markdown_end);
            builder.pop_div();
        }

        let actual_header_column_count = html_table_columns_count(&table.header);
        let actual_body_column_count = html_table_columns_count(&table.body);
        let max_column_count = actual_header_column_count.max(actual_body_column_count);

        if max_column_count == 0 {
            return;
        }

        let total_rows = table.header.len() + table.body.len();
        let mut grid_occupied = vec![vec![false; max_column_count]; total_rows];

        builder.push_div(div().flex(), &table.source_range, markdown_end);
        builder.push_div(
            div()
                .id(("html-table", table.source_range.start))
                .min_w_0()
                .grid()
                .when(self.style.table_columns_min_size, |this| {
                    this.w_full().grid_cols_min_content(max_column_count as u16)
                })
                .when(!self.style.table_columns_min_size, |this| {
                    this.grid_cols_max_content(max_column_count as u16)
                })
                .mb_2()
                .border(px(1.5))
                .border_color(cx.theme().colors().border)
                .rounded_sm()
                .overflow_hidden(),
            &table.source_range,
            markdown_end,
        );

        for (row_index, row) in table.header.iter().chain(table.body.iter()).enumerate() {
            let mut column_index = 0;

            for cell in &row.columns {
                while column_index < max_column_count && grid_occupied[row_index][column_index] {
                    column_index += 1;
                }

                if column_index >= max_column_count {
                    break;
                }

                let max_span = max_column_count.saturating_sub(column_index);
                let text_align = match cell.alignment {
                    Alignment::Left => TextAlign::Left,
                    Alignment::Center => TextAlign::Center,
                    Alignment::Right => TextAlign::Right,
                    _ => self.style.base_text_style.text_align,
                };

                let mut cell_div = div()
                    .col_span(cell.col_span.min(max_span) as u16)
                    .row_span(cell.row_span.min(total_rows - row_index) as u16)
                    .flex()
                    .flex_col()
                    .when(column_index > 0, |this| this.border_l_1())
                    .when(row_index > 0, |this| this.border_t_1())
                    .border_color(cx.theme().colors().border)
                    .px_2()
                    .py_1()
                    .h_full()
                    .when(cell.is_header, |this| {
                        this.bg(cx.theme().colors().title_bar_background)
                    })
                    .when(!cell.is_header && row_index % 2 == 1, |this| {
                        this.bg(cx.theme().colors().panel_background)
                    });

                cell_div = match cell.alignment {
                    Alignment::Center => cell_div.items_center(),
                    Alignment::Right => cell_div.items_end(),
                    _ => cell_div,
                };

                builder.push_text_style(TextStyleRefinement {
                    text_align: Some(text_align),
                    ..Default::default()
                });
                builder.push_div(cell_div, &table.source_range, markdown_end);
                builder.push_div(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .w_full()
                        .justify_center()
                        .text_align(text_align),
                    &table.source_range,
                    markdown_end,
                );
                self.render_html_paragraph(
                    &cell.children,
                    source_allocator,
                    builder,
                    cx,
                    markdown_end,
                );
                builder.pop_div();
                builder.pop_div();
                builder.pop_text_style();

                for row_offset in 0..cell.row_span {
                    for column_offset in 0..cell.col_span {
                        if row_index + row_offset < total_rows
                            && column_index + column_offset < max_column_count
                        {
                            grid_occupied[row_index + row_offset][column_index + column_offset] =
                                true;
                        }
                    }
                }

                column_index += cell.col_span;
            }

            while column_index < max_column_count {
                if grid_occupied[row_index][column_index] {
                    column_index += 1;
                    continue;
                }

                builder.push_div(
                    div()
                        .when(column_index > 0, |this| this.border_l_1())
                        .when(row_index > 0, |this| this.border_t_1())
                        .border_color(cx.theme().colors().border)
                        .when(row_index % 2 == 1, |this| {
                            this.bg(cx.theme().colors().panel_background)
                        }),
                    &table.source_range,
                    markdown_end,
                );
                builder.pop_div();
                column_index += 1;
            }
        }
        builder.pop_div();
        builder.pop_div();
    }

    fn render_html_paragraph(
        &self,
        paragraph: &HtmlParagraph,
        source_allocator: &mut HtmlSourceAllocator,
        builder: &mut MarkdownElementBuilder,
        cx: &mut App,
        _markdown_end: usize,
    ) {
        for chunk in paragraph {
            match chunk {
                HtmlParagraphChunk::Text(text) => {
                    self.render_html_text(text, source_allocator, builder, cx);
                }
                HtmlParagraphChunk::Image(image) => {
                    self.render_html_image(image, builder, cx);
                }
            }
        }
    }

    fn render_html_text(
        &self,
        text: &ParsedHtmlText,
        source_allocator: &mut HtmlSourceAllocator,
        builder: &mut MarkdownElementBuilder,
        cx: &mut App,
    ) {
        for (Range { start, end }, piece) in html_text_pieces(text) {
            let source_range = source_allocator.allocate(&builder.source, piece);

            let mut refinement = TextStyleRefinement::default();
            let mut has_refinement = false;

            for (highlight_range, style) in &text.highlights {
                if highlight_range.start < end && highlight_range.end > start {
                    apply_html_highlight_style(&mut refinement, style);
                    has_refinement = true;
                }
            }

            let link = text.links.iter().find_map(|(link_range, link)| {
                if link_range.start < end && link_range.end > start {
                    Some(link.clone())
                } else {
                    None
                }
            });

            if let Some(link) = link.as_ref() {
                builder.push_link(link.clone(), source_range.clone());
                let link_style = self
                    .style
                    .link_callback
                    .as_ref()
                    .and_then(|callback| callback(link.as_ref(), cx))
                    .unwrap_or_else(|| self.style.link.clone());
                builder.push_text_style(link_style);
            }

            if has_refinement {
                builder.push_text_style(refinement);
            }

            builder.push_text(piece, source_range);

            if has_refinement {
                builder.pop_text_style();
            }

            if link.is_some() {
                builder.pop_text_style();
            }
        }
    }

    fn render_html_image(&self, image: &HtmlImage, builder: &mut MarkdownElementBuilder, cx: &App) {
        let Some(source) = self
            .image_resolver
            .as_ref()
            .and_then(|resolve| resolve(image.dest_url.as_ref(), cx))
        else {
            return;
        };

        self.push_markdown_image(
            builder,
            &image.source_range,
            source,
            image.dest_url.clone(),
            image.alt_text.clone(),
            image.width,
            image.height,
        );
    }
}

fn apply_html_highlight_style(refinement: &mut TextStyleRefinement, style: &HtmlHighlightStyle) {
    if style.weight != FontWeight::default() {
        refinement.font_weight = Some(style.weight);
    }

    if style.oblique {
        refinement.font_style = Some(FontStyle::Oblique);
    } else if style.italic {
        refinement.font_style = Some(FontStyle::Italic);
    }

    if style.underline {
        refinement.underline = Some(UnderlineStyle {
            thickness: px(1.),
            color: None,
            ..Default::default()
        });
    }

    if style.strikethrough {
        refinement.strikethrough = Some(StrikethroughStyle {
            thickness: px(1.),
            color: None,
        });
    }
}

fn html_list_item_prefix(order: usize, ordered: bool, depth: usize) -> String {
    let index = order.saturating_sub(1);
    const NUMBERED_PREFIXES_1: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    const NUMBERED_PREFIXES_2: &str = "abcdefghijklmnopqrstuvwxyz";
    const BULLETS: [&str; 5] = ["•", "◦", "▪", "‣", "⁃"];

    if ordered {
        match depth {
            0 => format!("{}. ", order),
            1 => format!(
                "{}. ",
                NUMBERED_PREFIXES_1
                    .chars()
                    .nth(index % NUMBERED_PREFIXES_1.len())
                    .unwrap()
            ),
            _ => format!(
                "{}. ",
                NUMBERED_PREFIXES_2
                    .chars()
                    .nth(index % NUMBERED_PREFIXES_2.len())
                    .unwrap()
            ),
        }
    } else {
        let depth = depth.min(BULLETS.len() - 1);
        format!("{} ", BULLETS[depth])
    }
}

fn html_table_columns_count(rows: &[ParsedHtmlTableRow]) -> usize {
    let mut actual_column_count = 0;
    for row in rows {
        actual_column_count = actual_column_count.max(
            row.columns
                .iter()
                .map(|column| column.col_span)
                .sum::<usize>(),
        );
    }
    actual_column_count
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, size};
    use ui::prelude::*;

    use crate::{
        CodeBlockRenderer, CopyButtonVisibility, Markdown, MarkdownElement, MarkdownOptions,
        MarkdownStyle,
    };

    fn ensure_theme_initialized(cx: &mut TestAppContext) {
        cx.update(|cx| {
            if !cx.has_global::<settings::SettingsStore>() {
                settings::init(cx);
            }
            if !cx.has_global::<theme::GlobalTheme>() {
                theme_settings::init(theme::LoadThemes::JustBase, cx);
            }
        });
    }

    use crate::WrapButtonVisibility;

    fn render_markdown_text(markdown: &str, cx: &mut TestAppContext) -> crate::RenderedText {
        struct TestWindow;

        impl Render for TestWindow {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }

        ensure_theme_initialized(cx);

        let (_, cx) = cx.add_window_view(|_, _| TestWindow);
        let markdown = cx.new(|cx| Markdown::new(markdown.to_string().into(), None, None, cx));
        cx.run_until_parked();
        let (rendered, _) = cx.draw(
            Default::default(),
            size(px(600.0), px(600.0)),
            |_window, _cx| {
                MarkdownElement::new(markdown, MarkdownStyle::default()).code_block_renderer(
                    CodeBlockRenderer::Default {
                        copy_button_visibility: CopyButtonVisibility::Hidden,
                        wrap_button_visibility: WrapButtonVisibility::Hidden,
                        border: false,
                    },
                )
            },
        );
        rendered.text
    }

    #[gpui::test]
    fn test_html_block_rendering_smoke(cx: &mut TestAppContext) {
        let rendered = render_markdown_text(
            "<h1>Hello</h1><blockquote><p>world</p></blockquote><ul><li>item</li></ul>",
            cx,
        );

        let rendered_lines = rendered
            .lines
            .iter()
            .map(|line| line.layout.wrapped_text())
            .collect::<Vec<_>>();

        assert_eq!(
            rendered_lines.concat().replace('\n', ""),
            "<h1>Hello</h1><blockquote><p>world</p></blockquote><ul><li>item</li></ul>"
        );
    }

    #[gpui::test]
    fn test_html_block_rendering_can_be_enabled(cx: &mut TestAppContext) {
        struct TestWindow;

        impl Render for TestWindow {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }

        ensure_theme_initialized(cx);

        let (_, cx) = cx.add_window_view(|_, _| TestWindow);
        let markdown = cx.new(|cx| {
            Markdown::new_with_options(
                "<h1>Hello</h1><blockquote><p>world</p></blockquote><ul><li>item</li></ul>".into(),
                None,
                None,
                MarkdownOptions {
                    parse_html: true,
                    ..Default::default()
                },
                cx,
            )
        });
        cx.run_until_parked();
        let (rendered, _) = cx.draw(
            Default::default(),
            size(px(600.0), px(600.0)),
            |_window, _cx| {
                MarkdownElement::new(markdown, MarkdownStyle::default()).code_block_renderer(
                    CodeBlockRenderer::Default {
                        copy_button_visibility: CopyButtonVisibility::Hidden,
                        wrap_button_visibility: WrapButtonVisibility::Hidden,
                        border: false,
                    },
                )
            },
        );

        let rendered_lines = rendered
            .text
            .lines
            .iter()
            .map(|line| line.layout.wrapped_text())
            .collect::<Vec<_>>();

        assert_eq!(rendered_lines[0], "Hello");
        assert_eq!(rendered_lines[1], "world");
        assert!(rendered_lines.iter().any(|line| line.contains("item")));
    }
}
