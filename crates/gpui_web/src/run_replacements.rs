use crate::canvas_fallback::classify_canvas_fallback;
use gpui::{FontId, FontRun, LineLayout, Pixels, Point, ShapedGlyph, ShapedGlyphs, ShapedRun};
use smallvec::SmallVec;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, PartialEq)]
pub(crate) struct Candidate {
    pub(crate) source: Range<usize>,
    pub(crate) font_id: FontId,
    pub(crate) is_emoji: bool,
    pub(crate) color: bool,
    pub(crate) glyphs: Option<GlyphSpan>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct GlyphSpan {
    pub(crate) range: Range<usize>,
    pub(crate) position: Point<Pixels>,
    pub(crate) end_x: Pixels,
    pub(crate) contiguous: bool,
    pub(crate) missing: bool,
    pub(crate) native_color: bool,
}

pub(crate) fn collect_candidates(
    text: &str,
    font_runs: &[FontRun],
    layout: &LineLayout,
) -> Vec<Candidate> {
    let mut font_runs = font_runs.iter().peekable();
    let mut font_run = font_runs.next();
    let mut run_end = font_run.map_or(0, |run| run.len);
    let mut candidates = Vec::new();
    for (start, grapheme) in text.grapheme_indices(true) {
        while start >= run_end {
            font_run = font_runs.next();
            let Some(run) = font_run else { break };
            run_end += run.len;
        }
        let Some(run) = font_run else { break };
        // Paint-only run boundaries must not split a fallback grapheme.
        while let Some(next_run) = font_runs.next_if(|next| next.font_id == run.font_id) {
            run_end += next_run.len;
        }
        let end = start + grapheme.len();
        if end > run_end {
            continue;
        }
        let Some(fallback) = classify_canvas_fallback(grapheme) else {
            continue;
        };
        candidates.push(Candidate {
            source: start..end,
            font_id: run.font_id,
            is_emoji: fallback.is_emoji,
            color: fallback.emoji_presentation,
            glyphs: None,
        });
    }
    if candidates.is_empty() {
        return candidates;
    }

    let mut glyphs = layout
        .runs
        .iter()
        .flat_map(|run| run.glyphs.iter())
        .enumerate()
        .peekable();
    while let Some((index, glyph)) = glyphs.next() {
        let candidate_index =
            candidates.partition_point(|candidate| candidate.source.end <= glyph.index);
        let Some(candidate) = candidates
            .get_mut(candidate_index)
            .filter(|candidate| candidate.source.contains(&glyph.index))
        else {
            continue;
        };
        let span = candidate.glyphs.get_or_insert_with(|| GlyphSpan {
            range: index..index,
            position: glyph.position,
            end_x: glyph.position.x,
            contiguous: true,
            missing: false,
            native_color: true,
        });
        span.contiguous &= span.range.end == index;
        span.range.end = index + 1;
        span.end_x = glyphs
            .peek()
            .map_or(layout.width, |(_, next)| next.position.x);
        span.missing |= glyph.id.0 == 0;
        span.native_color &= glyph.is_emoji;
    }
    candidates
}

pub(crate) struct Replacement {
    pub(crate) glyph_range: Range<usize>,
    pub(crate) font_id: FontId,
    pub(crate) glyph: ShapedGlyph,
    pub(crate) width_delta: Pixels,
}

struct Segment {
    font_id: FontId,
    length: usize,
}

enum Run {
    Intact(ShapedRun),
    Edited {
        glyphs: Vec<ShapedGlyph>,
        segments: SmallVec<[Segment; 4]>,
    },
}

/// Ranges refer to the original flattened glyph stream and must be sorted,
/// non-overlapping, nonempty, and in bounds.
pub(crate) fn apply_replacements(layout: &mut LineLayout, replacements: Vec<Replacement>) {
    if replacements.is_empty() {
        return;
    }

    let mut replacements = replacements.into_iter().peekable();
    let mut original_index = 0;
    let mut consumed_end = 0;
    let mut shift = Pixels::ZERO;
    let mut runs: SmallVec<[Run; 4]> = SmallVec::new();
    let mut spare_buffers: SmallVec<[Vec<ShapedGlyph>; 4]> = SmallVec::new();
    let mut final_run_count = 0;

    for mut run in layout.runs.drain(..) {
        if run.glyphs.is_empty() {
            spare_buffers.push(run.glyphs.into_vec());
            continue;
        }

        let run_end = original_index + run.glyphs.len();
        if original_index >= consumed_end
            && replacements
                .peek()
                .is_none_or(|replacement| replacement.glyph_range.start >= run_end)
        {
            original_index = run_end;
            if shift != Pixels::ZERO {
                run.glyphs.translate(0, shift);
            }
            final_run_count += 1;
            runs.push(Run::Intact(run));
            continue;
        }

        let ShapedRun { font_id, glyphs } = run;
        let mut glyphs = glyphs.into_vec();
        let mut segments: SmallVec<[Segment; 4]> = SmallVec::new();
        glyphs.retain_mut(|glyph| {
            let index = original_index;
            original_index += 1;
            if index < consumed_end {
                return false;
            }

            let font_id = if let Some(replacement) =
                replacements.next_if(|replacement| replacement.glyph_range.start == index)
            {
                consumed_end = replacement.glyph_range.end;
                *glyph = replacement.glyph;
                glyph.position.x += shift;
                shift += replacement.width_delta;
                replacement.font_id
            } else {
                glyph.position.x += shift;
                font_id
            };

            if let Some(segment) = segments.last_mut().filter(|last| last.font_id == font_id) {
                segment.length += 1;
            } else {
                segments.push(Segment { font_id, length: 1 });
            }
            true
        });

        if segments.is_empty() {
            spare_buffers.push(glyphs);
        } else {
            final_run_count += segments.len();
            runs.push(Run::Edited { glyphs, segments });
        }
    }
    layout.width += shift;

    layout.runs.reserve(final_run_count);
    // Drain suffixes first so each original run's prefix keeps its allocation.
    for run in runs.into_iter().rev() {
        let (mut glyphs, segments) = match run {
            Run::Intact(run) => {
                layout.runs.push(run);
                continue;
            }
            Run::Edited { glyphs, segments } => (glyphs, segments),
        };
        let Some((prefix, suffixes)) = segments.split_first() else {
            continue;
        };
        for &Segment { font_id, length } in suffixes.iter().rev() {
            let start = glyphs.len() - length;
            let mut suffix = spare_buffers.pop().unwrap_or_default();
            suffix.extend(glyphs.drain(start..));
            layout.runs.push(ShapedRun {
                font_id,
                glyphs: ShapedGlyphs::from_vec(suffix),
            });
        }
        layout.runs.push(ShapedRun {
            font_id: prefix.font_id,
            glyphs: ShapedGlyphs::from_vec(glyphs),
        });
    }
    layout.runs.reverse();
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context as _, Result};
    use gpui::{GlyphId, point, px};

    fn source_glyph(index: usize, x: f32, id: u32, color: bool) -> ShapedGlyph {
        ShapedGlyph {
            id: GlyphId(id),
            position: point(px(x), px(2.0)),
            index,
            is_emoji: color,
        }
    }

    #[test]
    fn candidates_capture_bounds_without_a_flattened_vector() -> Result<()> {
        let text = "中a文 ";
        let mut layout = layout(&[2, 0, 2]);
        layout.width = px(50.0);
        layout.runs[0].glyphs = ShapedGlyphs::from_vec(vec![
            source_glyph(0, 0.0, 0, false),
            source_glyph(3, 10.0, 1, false),
        ]);
        layout.runs[2].glyphs = ShapedGlyphs::from_vec(vec![
            source_glyph(4, 25.0, 0, false),
            source_glyph(7, 40.0, 3, false),
        ]);
        let candidates = collect_candidates(
            text,
            &[FontRun {
                len: text.len(),
                font_id: FontId(7),
            }],
            &layout,
        );
        assert_eq!(candidates.len(), 2);
        let first = candidates.first().context("missing first candidate")?;
        assert_eq!(first.source, 0..3);
        assert_eq!(first.font_id, FontId(7));
        assert_eq!(
            first.glyphs,
            Some(GlyphSpan {
                range: 0..1,
                position: point(px(0.0), px(2.0)),
                end_x: px(10.0),
                contiguous: true,
                missing: true,
                native_color: false,
            })
        );
        let last = candidates.last().context("missing last candidate")?;
        assert_eq!(last.source, 4..7);
        let span = last.glyphs.as_ref().context("missing glyph span")?;
        assert_eq!(span.range, 2..3);
        assert_eq!(span.position.x, px(25.0));
        assert_eq!(span.end_x, px(40.0));
        Ok(())
    }

    #[test]
    fn candidates_keep_graphemes_across_same_font_boundaries() -> Result<()> {
        let text = "か\u{3099}";
        let mut layout = layout(&[1, 1]);
        layout.runs[0].glyphs = ShapedGlyphs::from_vec(vec![source_glyph(0, 0.0, 0, false)]);
        layout.runs[1].glyphs = ShapedGlyphs::from_vec(vec![source_glyph(3, 10.0, 0, false)]);
        let mut font_runs = [
            FontRun {
                len: 3,
                font_id: FontId(7),
            },
            FontRun {
                len: 3,
                font_id: FontId(7),
            },
        ];
        let candidates = collect_candidates(text, &font_runs, &layout);
        assert_eq!(candidates.len(), 1);
        let span = candidates
            .first()
            .and_then(|candidate| candidate.glyphs.as_ref())
            .context("missing glyph span")?;
        assert_eq!(span.range, 0..2);
        assert_eq!(span.position.x, px(0.0));
        assert_eq!(span.end_x, layout.width);
        assert!(span.contiguous);

        font_runs[1].font_id = FontId(8);
        assert!(collect_candidates(text, &font_runs, &layout).is_empty());
        Ok(())
    }

    #[test]
    fn candidates_handle_nonmonotonic_and_disjoint_source_indices() -> Result<()> {
        let mut layout = layout(&[3]);
        layout.width = px(50.0);
        layout.runs[0].glyphs = ShapedGlyphs::from_vec(vec![
            source_glyph(3, 0.0, 0, false),
            source_glyph(0, 20.0, 0, false),
            source_glyph(3, 30.0, 0, false),
        ]);
        let candidates = collect_candidates(
            "中文",
            &[FontRun {
                len: 6,
                font_id: FontId(7),
            }],
            &layout,
        );
        let first = candidates
            .first()
            .and_then(|candidate| candidate.glyphs.as_ref())
            .context("missing first span")?;
        assert_eq!(first.range, 1..2);
        assert_eq!(first.position.x, px(20.0));
        assert_eq!(first.end_x, px(30.0));
        assert!(first.contiguous);
        let last = candidates
            .last()
            .and_then(|candidate| candidate.glyphs.as_ref())
            .context("missing last span")?;
        assert_eq!(last.range, 0..3);
        assert_eq!(last.position.x, px(0.0));
        assert_eq!(last.end_x, layout.width);
        assert!(!last.contiguous);
        Ok(())
    }

    #[test]
    fn candidates_preserve_native_coverage_and_color() -> Result<()> {
        let mut layout = layout(&[1]);
        let font_runs = [FontRun {
            len: "😀".len(),
            font_id: FontId(7),
        }];
        for (id, color) in [(0, false), (1, false), (0, true), (1, true)] {
            layout.runs[0].glyphs = ShapedGlyphs::from_vec(vec![source_glyph(0, 0.0, id, color)]);
            let candidates = collect_candidates("😀", &font_runs, &layout);
            let candidate = candidates.first().context("missing candidate")?;
            assert!(candidate.color);
            let span = candidate.glyphs.as_ref().context("missing span")?;
            assert_eq!(span.missing, id == 0);
            assert_eq!(span.native_color, color);
        }
        layout.runs[0].glyphs = ShapedGlyphs::default();
        let candidates = collect_candidates("😀", &font_runs, &layout);
        assert!(
            candidates
                .first()
                .context("missing candidate")?
                .glyphs
                .is_none()
        );
        Ok(())
    }

    fn glyph(index: usize) -> ShapedGlyph {
        ShapedGlyph {
            id: GlyphId(index as u32),
            position: point(px(index as f32 * 10.0), px(2.0)),
            index: index * 2,
            is_emoji: false,
        }
    }

    fn layout(run_lengths: &[usize]) -> LineLayout {
        let mut index = 0;
        let runs = run_lengths
            .iter()
            .enumerate()
            .map(|(font, length)| {
                let glyphs = (index..index + length).map(glyph).collect();
                index += length;
                ShapedRun {
                    font_id: FontId(font),
                    glyphs,
                }
            })
            .collect();
        LineLayout {
            runs,
            width: px(index as f32 * 10.0),
            font_size: px(14.0),
            ascent: px(11.0),
            descent: px(3.0),
            len: index * 2,
        }
    }

    fn replacement(range: Range<usize>, font_id: usize, delta: f32) -> Replacement {
        let mut glyph = glyph(range.start);
        glyph.id = GlyphId(999);
        glyph.position.x += px(1.0);
        glyph.position.y = px(7.0);
        glyph.is_emoji = true;
        Replacement {
            glyph_range: range,
            font_id: FontId(font_id),
            glyph,
            width_delta: px(delta),
        }
    }

    fn reference(layout: &mut LineLayout, replacements: Vec<Replacement>) {
        let original = std::mem::take(&mut layout.runs);
        let mut replacements = replacements.into_iter().peekable();
        let mut shift = Pixels::ZERO;
        let mut consumed_end = 0;
        for (index, (font_id, mut glyph)) in original
            .into_iter()
            .flat_map(|run| {
                run.glyphs
                    .into_iter()
                    .map(move |glyph| (run.font_id, glyph))
            })
            .enumerate()
        {
            if index < consumed_end {
                continue;
            }
            let font_id = if replacements
                .peek()
                .is_some_and(|replacement| replacement.glyph_range.start == index)
            {
                let replacement = replacements.next().expect("peeked replacement");
                glyph = replacement.glyph;
                glyph.position.x += shift;
                shift += replacement.width_delta;
                consumed_end = replacement.glyph_range.end;
                replacement.font_id
            } else {
                glyph.position.x += shift;
                font_id
            };
            if let Some(run) = layout.runs.last_mut().filter(|run| run.font_id == font_id) {
                run.glyphs.push(glyph);
            } else {
                layout.runs.push(ShapedRun {
                    font_id,
                    glyphs: ShapedGlyphs::from_vec(vec![glyph]),
                });
            }
        }
        layout.width += shift;
    }

    fn assert_equal(actual: &LineLayout, expected: &LineLayout) {
        let flatten = |layout: &LineLayout| {
            layout
                .runs
                .iter()
                .flat_map(|run| {
                    run.glyphs.iter().map(move |glyph| {
                        (
                            run.font_id,
                            glyph.id,
                            glyph.position,
                            glyph.index,
                            glyph.is_emoji,
                        )
                    })
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(flatten(actual), flatten(expected));
        assert_eq!(actual.width, expected.width);
        assert_eq!(actual.font_size, expected.font_size);
        assert_eq!(actual.ascent, expected.ascent);
        assert_eq!(actual.descent, expected.descent);
        assert_eq!(actual.len, expected.len);
    }

    fn glyph_allocation(glyphs: &mut ShapedGlyphs) -> (*const ShapedGlyph, usize) {
        let buffer = std::mem::take(glyphs).into_vec();
        let allocation = (buffer.as_ptr(), buffer.capacity());
        *glyphs = ShapedGlyphs::from_vec(buffer);
        allocation
    }

    #[test]
    fn no_replacements_preserves_even_empty_runs() {
        let mut actual = layout(&[0, 3, 0]);
        let pointer = actual.runs.as_ptr();
        let glyph_pointer = actual.runs[1].glyphs.as_ptr();
        apply_replacements(&mut actual, vec![]);
        assert_eq!(actual.runs.len(), 3);
        assert_eq!(actual.runs.as_ptr(), pointer);
        assert_eq!(actual.runs[1].glyphs.as_ptr(), glyph_pointer);
        assert_equal(&actual, &layout(&[0, 3, 0]));
        apply_replacements(&mut layout(&[]), vec![]);
        apply_replacements(&mut layout(&[0, 0]), vec![]);
    }

    #[test]
    fn whole_run_reuses_both_allocations() {
        let mut actual = layout(&[8]);
        actual.runs.reserve(4);
        let mut glyphs = std::mem::take(&mut actual.runs[0].glyphs).into_vec();
        glyphs.reserve(10);
        actual.runs[0].glyphs = ShapedGlyphs::from_vec(glyphs);
        let runs = (actual.runs.as_ptr(), actual.runs.capacity());
        let glyphs = glyph_allocation(&mut actual.runs[0].glyphs);
        apply_replacements(&mut actual, vec![replacement(0..8, 9, -20.0)]);
        assert_eq!((actual.runs.as_ptr(), actual.runs.capacity()), runs);
        assert_eq!(glyph_allocation(&mut actual.runs[0].glyphs), glyphs);
        assert_eq!(actual.runs[0].font_id, FontId(9));
        assert_eq!(actual.runs[0].glyphs.len(), 1);
    }

    #[test]
    fn splits_reuse_outer_prefix_unaffected_and_emptied_buffers() {
        let mut actual = layout(&[4, 4, 3]);
        actual.runs.reserve(8);
        let outer = (actual.runs.as_ptr(), actual.runs.capacity());
        let prefix = actual.runs[0].glyphs.as_ptr();
        let emptied = glyph_allocation(&mut actual.runs[1].glyphs);
        let unaffected = actual.runs[2].glyphs.as_ptr();
        apply_replacements(&mut actual, vec![replacement(2..8, 9, -3.0)]);
        assert_eq!((actual.runs.as_ptr(), actual.runs.capacity()), outer);
        assert_eq!(actual.runs[0].glyphs.as_ptr(), prefix);
        assert_eq!(glyph_allocation(&mut actual.runs[1].glyphs), emptied);
        assert_eq!(actual.runs[2].glyphs.as_ptr(), unaffected);
        let mut expected = layout(&[4, 4, 3]);
        reference(&mut expected, vec![replacement(2..8, 9, -3.0)]);
        assert_equal(&actual, &expected);
    }

    #[test]
    fn untouched_runs_keep_paint_order_and_allocations_between_replacements() {
        let mut actual = layout(&[2, 1, 3, 1, 3]);
        actual.runs[2].glyphs = ShapedGlyphs::from_vec(vec![glyph(5), glyph(3), glyph(4)]);
        actual.runs[4].glyphs = ShapedGlyphs::from_vec(vec![glyph(9), glyph(8), glyph(7)]);
        let mut expected = layout(&[2, 1, 3, 1, 3]);
        expected.runs.clone_from(&actual.runs);
        let untouched = [0, 2, 4];
        let allocations = untouched.map(|index| actual.runs[index].glyphs.as_ptr());
        let replacements = || vec![replacement(2..3, 9, 3.0), replacement(6..7, 9, -3.0)];

        apply_replacements(&mut actual, replacements());
        reference(&mut expected, replacements());

        assert_equal(&actual, &expected);
        assert_eq!(actual.runs.len(), 5);
        assert_eq!(
            untouched.map(|index| actual.runs[index].glyphs.as_ptr()),
            allocations
        );
    }

    #[test]
    fn multiple_splits_and_shifts() {
        let mut actual = layout(&[7, 2, 3]);
        actual.runs.reserve(12);
        let outer = actual.runs.as_ptr();
        let mut expected = layout(&[7, 2, 3]);
        let replacements = || {
            vec![
                replacement(1..2, 9, 3.0),
                replacement(3..5, 8, -7.0),
                replacement(6..10, 9, 2.0),
            ]
        };
        apply_replacements(&mut actual, replacements());
        reference(&mut expected, replacements());
        assert_equal(&actual, &expected);
        assert_eq!(actual.runs.as_ptr(), outer);
    }

    #[test]
    fn exhaustive_small_streams_match_reference() {
        // Base-four choices at each original glyph: keep, start a native-font
        // replacement, start a fallback replacement, or extend the previous one.
        for first in 0..=4 {
            for second in 0..=4 - first {
                let lengths = [first, 0, second, 4 - first - second];
                for choices in 0usize..4usize.pow(4) {
                    let replacements = || {
                        let mut replacements: Vec<Replacement> = Vec::new();
                        for index in 0..4 {
                            match (choices >> (2 * index)) & 3 {
                                0 => {}
                                1 => replacements.push(replacement(index..index + 1, 0, 2.0)),
                                2 => replacements.push(replacement(index..index + 1, 9, -3.0)),
                                _ => {
                                    if let Some(previous) = replacements
                                        .last_mut()
                                        .filter(|previous| previous.glyph_range.end == index)
                                    {
                                        previous.glyph_range.end += 1;
                                    }
                                }
                            }
                        }
                        replacements
                    };
                    let mut actual = layout(&lengths);
                    let mut expected = layout(&lengths);
                    apply_replacements(&mut actual, replacements());
                    reference(&mut expected, replacements());
                    assert_equal(&actual, &expected);
                }
            }
        }
    }
}
