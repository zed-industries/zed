use crate::{Anchor, DisplayPoint, Editor, EditorSnapshot, HighlightKey};
use gpui::{App, ClipboardItem, Context, HighlightStyle, UnderlineStyle, Window, px};
use linkify::{LinkFinder, LinkKind};
use multi_buffer::{MultiBufferRow, MultiBufferSnapshot, ToPoint as _};
use std::ops::Range;
use text::{Bias, Point};

/// Bytes scanned on either side of a position when looking for a link, so that
/// very long lines (e.g. minified files) don't make detection expensive.
const MAX_SCAN_LEN: u32 = 2048;

/// A link recognized in the buffer text, independent of any language server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedLink {
    pub range: Range<Anchor>,
    pub target: DetectedLinkTarget,
}

/// Kept as an enum so that other kinds of targets (e.g. file paths) can be
/// added later without changing how links are highlighted or acted upon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectedLinkTarget {
    Url(String),
}

impl DetectedLinkTarget {
    pub fn url(&self) -> Option<&str> {
        match self {
            Self::Url(url) => Some(url),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct DetectedLinks {
    hovered: Option<DetectedLink>,
    at_cursor: Option<DetectedLink>,
}

impl Editor {
    pub(crate) fn update_hovered_detected_link(
        &mut self,
        point: Option<DisplayPoint>,
        snapshot: &EditorSnapshot,
        cx: &mut Context<Self>,
    ) {
        let hovered = point
            .filter(|_| self.mode().is_full() && !self.has_pending_selection())
            .and_then(|point| {
                let point = point.to_point(&snapshot.display_snapshot);
                detect_link_at(snapshot.buffer_snapshot(), point, false)
            });
        if hovered != self.detected_links.hovered {
            self.detected_links.hovered = hovered;
            self.refresh_detected_link_highlights(cx);
        }
    }

    pub(crate) fn refresh_detected_link_at_cursor(&mut self, cx: &mut Context<Self>) {
        let at_cursor = if self.mode().is_full() {
            let buffer = self.buffer.read(cx).snapshot(cx);
            let head = self.selections.newest_anchor().head().to_point(&buffer);
            detect_link_at(&buffer, head, true)
        } else {
            None
        };
        if at_cursor != self.detected_links.at_cursor {
            self.detected_links.at_cursor = at_cursor;
            self.refresh_detected_link_highlights(cx);
        }
    }

    pub(crate) fn detected_link_at(
        &self,
        point: DisplayPoint,
        cx: &mut Context<Self>,
    ) -> Option<DetectedLink> {
        let display_snapshot = self.display_snapshot(cx);
        let point = point.to_point(&display_snapshot);
        detect_link_at(display_snapshot.buffer_snapshot(), point, true)
    }

    fn refresh_detected_link_highlights(&mut self, cx: &mut Context<Self>) {
        let ranges = self
            .detected_links
            .hovered
            .iter()
            .chain(self.detected_links.at_cursor.iter())
            .map(|link| link.range.clone())
            .collect::<Vec<_>>();
        if ranges.is_empty() {
            self.clear_highlights(HighlightKey::DetectedLink, cx);
        } else {
            self.highlight_text(
                HighlightKey::DetectedLink,
                ranges,
                HighlightStyle {
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        ..UnderlineStyle::default()
                    }),
                    ..HighlightStyle::default()
                },
                cx,
            );
        }
    }
}

/// `include_end` allows a position directly after the link to match, which is
/// where a text cursor sits after typing or navigating past a link. A hovered
/// character position should not match there, as it belongs to the next character.
pub(crate) fn detect_link_at(
    buffer: &MultiBufferSnapshot,
    point: Point,
    include_end: bool,
) -> Option<DetectedLink> {
    let line_len = buffer.line_len(MultiBufferRow(point.row));
    let scan_start = buffer.clip_point(
        Point::new(point.row, point.column.saturating_sub(MAX_SCAN_LEN)),
        Bias::Left,
    );
    let scan_end = buffer.clip_point(
        Point::new(
            point.row,
            point.column.saturating_add(MAX_SCAN_LEN).min(line_len),
        ),
        Bias::Right,
    );
    let text = buffer
        .text_for_range(scan_start..scan_end)
        .collect::<String>();
    let column_in_text = point.column.checked_sub(scan_start.column)? as usize;

    let mut finder = LinkFinder::new();
    finder.kinds(&[LinkKind::Url]);
    let link = finder.links(&text).find(|link| {
        link.start() <= column_in_text
            && (column_in_text < link.end() || include_end && column_in_text == link.end())
    })?;

    let start = Point::new(point.row, scan_start.column + link.start() as u32);
    let end = Point::new(point.row, scan_start.column + link.end() as u32);
    Some(DetectedLink {
        range: buffer.anchor_after(start)..buffer.anchor_before(end),
        target: DetectedLinkTarget::Url(link.as_str().to_string()),
    })
}

pub(crate) fn open_detected_url(url: &str, window: &mut Window, cx: &mut App) {
    if client::parse_zed_link(url, cx).is_some() {
        window.dispatch_action(Box::new(zed_actions::OpenZedUrl { url: url.into() }), cx);
    } else {
        cx.open_url(url);
    }
}

pub(crate) fn copy_detected_url(url: &str, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(url.to_string()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CopyUrl, editor_tests::init_test, mouse_context_menu::deploy_context_menu,
        test::editor_lsp_test_context::EditorLspTestContext,
    };
    use gpui::Modifiers;
    use indoc::indoc;

    async fn test_context(cx: &mut gpui::TestAppContext) -> EditorLspTestContext {
        init_test(cx, |_| {});
        EditorLspTestContext::new_rust(lsp::ServerCapabilities::default(), cx).await
    }

    #[gpui::test]
    async fn test_hovered_url_is_underlined_without_modifier(cx: &mut gpui::TestAppContext) {
        let mut cx = test_context(cx).await;
        cx.set_state(indoc! {"
            ˇSee https://zed.dev/docs for details.
        "});
        cx.assert_editor_text_highlights(
            HighlightKey::DetectedLink,
            indoc! {"
            See https://zed.dev/docs for details.
        "},
        );

        let screen_coord = cx.pixel_position(indoc! {"
            See https://zed.dev/dˇocs for details.
        "});
        cx.simulate_mouse_move(screen_coord, None, Modifiers::none());
        cx.assert_editor_text_highlights(
            HighlightKey::DetectedLink,
            indoc! {"
            See «https://zed.dev/docsˇ» for details.
        "},
        );

        let screen_coord = cx.pixel_position(indoc! {"
            See https://zed.dev/docs for detaˇils.
        "});
        cx.simulate_mouse_move(screen_coord, None, Modifiers::none());
        cx.assert_editor_text_highlights(
            HighlightKey::DetectedLink,
            indoc! {"
            See https://zed.dev/docs for details.
        "},
        );
    }

    #[gpui::test]
    async fn test_url_at_cursor_is_underlined(cx: &mut gpui::TestAppContext) {
        let mut cx = test_context(cx).await;
        cx.set_state(indoc! {"
            See https://zed.dev/ˇdocs for details.
        "});
        cx.assert_editor_text_highlights(
            HighlightKey::DetectedLink,
            indoc! {"
            See «https://zed.dev/docsˇ» for details.
        "},
        );

        cx.set_state(indoc! {"
            See https://zed.dev/docsˇ for details.
        "});
        cx.assert_editor_text_highlights(
            HighlightKey::DetectedLink,
            indoc! {"
            See «https://zed.dev/docsˇ» for details.
        "},
        );

        cx.set_state(indoc! {"
            See https://zed.dev/docs for ˇdetails.
        "});
        cx.assert_editor_text_highlights(
            HighlightKey::DetectedLink,
            indoc! {"
            See https://zed.dev/docs for details.
        "},
        );
    }

    #[gpui::test]
    async fn test_copy_url_at_cursor(cx: &mut gpui::TestAppContext) {
        let mut cx = test_context(cx).await;
        cx.set_state(indoc! {"
            See https://zed.dev/ˇdocs for details.
        "});
        cx.update_editor(|editor, window, cx| editor.copy_url(&CopyUrl, window, cx));
        cx.run_until_parked();
        let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(clipboard.as_deref(), Some("https://zed.dev/docs"));
    }

    #[gpui::test]
    async fn test_context_menu_opens_url_under_mouse(cx: &mut gpui::TestAppContext) {
        let mut cx = test_context(cx).await;
        cx.set_state(indoc! {"
            ˇSee https://zed.dev/docs for details.
        "});
        let point = cx.display_point(indoc! {"
            See https://zed.dev/dˇocs for details.
        "});

        cx.update_editor(|editor, window, cx| {
            deploy_context_menu(editor, Some(Default::default()), point, window, cx);
            let context_menu = editor
                .mouse_context_menu
                .as_ref()
                .map(|menu| menu.context_menu.clone())
                .expect("context menu should be deployed");
            context_menu.update(cx, |menu, cx| {
                menu.select_first(&menu::SelectFirst, window, cx);
                menu.confirm(&menu::Confirm, window, cx);
            });
        });

        assert_eq!(cx.opened_url(), Some("https://zed.dev/docs".into()));
    }
}
