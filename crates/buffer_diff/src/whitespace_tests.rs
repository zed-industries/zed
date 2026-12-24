use super::*;
use gpui::TestAppContext;
use pretty_assertions::assert_eq;
use rand::{Rng as _, rngs::StdRng};
use std::ops::{Range, RangeInclusive};
use text::{Buffer, BufferId, ReplicaId, Rope, ToPoint as _};

#[gpui::test]
async fn test_whitespace_diff_modes_corpus(cx: &mut gpui::TestAppContext) {
    use gpui::BorrowAppContext as _;
    use settings::SettingsStore;

    cx.update(|cx| {
        let store = SettingsStore::new(cx, &settings::default_settings());
        cx.set_global(store);
    });

    #[derive(Debug, PartialEq, Eq)]
    struct HunkExpectation {
        base_rows: Range<u32>,
        buffer_rows: Range<u32>,
        base_words: Vec<String>,
        buffer_words: Vec<String>,
    }

    async fn run_case(
        base_text: Option<&str>,
        buffer_text: &str,
        mode: WhitespaceDiffMode,
        word_diff_enabled: bool,
        cx: &mut gpui::TestAppContext,
    ) -> (
        Vec<HunkExpectation>,
        BufferDiffSnapshot,
        text::BufferSnapshot,
    ) {
        let mode_name = match mode {
            WhitespaceDiffMode::None => "none",
            WhitespaceDiffMode::TrimWhitespace => "trim_whitespace",
            WhitespaceDiffMode::IgnoreWhitespace => "ignore_whitespace",
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines => {
                "ignore_whitespace_and_empty_lines"
            }
        };
        let user_settings = format!(
            r#"{{"whitespace_diff_mode": "{mode_name}", "word_diff_enabled": {word_diff_enabled}}}"#
        );
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.set_user_settings(&user_settings, cx).unwrap();
            });
        });
        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            buffer_text.to_string(),
        );
        let buffer_snapshot = buffer.snapshot();
        let diff = cx.new(|cx| BufferDiff::new(&buffer_snapshot, None, None, cx));
        let _diff_view = open_settings_view(&diff, cx);
        cx.run_until_parked();
        diff.update(cx, |diff, cx| {
            diff.set_base_text(base_text.map(Arc::from), buffer_snapshot.clone(), cx)
        })
        .await;
        cx.run_until_parked();
        let diff_snapshot = diff.read_with(cx, |diff, cx| diff.snapshot(cx));
        let base_rope = base_text.map(Rope::from).unwrap_or_default();
        let base_str = base_text.unwrap_or_default();
        let buffer_str = buffer_snapshot.text();
        let hunks = diff_snapshot
            .view(WhitespaceDiffFilter::FollowSettings)
            .hunks(&buffer_snapshot)
            .map(|hunk| {
                let base_start_row = base_rope
                    .offset_to_point(hunk.diff_base_byte_range.start)
                    .row;
                let base_end_row = base_rope.offset_to_point(hunk.diff_base_byte_range.end).row;
                let buffer_point_range = hunk.buffer_range.to_point(&buffer_snapshot);
                let base_hunk_slice = &base_str[hunk.diff_base_byte_range.clone()];
                let base_words = hunk
                    .base_word_diffs
                    .iter()
                    .map(|range| base_hunk_slice[range.clone()].to_string())
                    .collect();
                let buffer_words = hunk
                    .buffer_word_diffs
                    .iter()
                    .map(|range| {
                        let offset_range = range.to_offset(&buffer_snapshot);
                        buffer_str[offset_range].to_string()
                    })
                    .collect();
                HunkExpectation {
                    base_rows: base_start_row..base_end_row,
                    buffer_rows: buffer_point_range.start.row..buffer_point_range.end.row,
                    base_words,
                    buffer_words,
                }
            })
            .collect();
        (hunks, diff_snapshot, buffer_snapshot.clone())
    }

    // Case 1: leading & trailing whitespace only
    let before = "    println!(\"hello\");\n";
    let after = "      println!(\"hello\");  \n";
    let (hunks, snapshot, _) =
        run_case(Some(before), after, WhitespaceDiffMode::None, true, cx).await;
    assert_eq!(hunks.len(), 1);
    assert_eq!(
        snapshot
            .view(WhitespaceDiffFilter::FollowSettings)
            .changed_row_counts(),
        (1, 1)
    );
    for mode in [
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
    ] {
        let (hunks, snapshot, _) = run_case(Some(before), after, mode, true, cx).await;
        assert!(hunks.is_empty(), "mode {mode:?} should hide Case 1");
        assert!(!snapshot.is_empty());
        assert!(
            snapshot
                .view(WhitespaceDiffFilter::FollowSettings)
                .is_empty()
        );
        assert_eq!(
            snapshot
                .view(WhitespaceDiffFilter::FollowSettings)
                .changed_row_counts(),
            (0, 0)
        );
    }

    // Case 2: leading/trailing whitespace + code edit on same line
    let before = "let count = 1;\n";
    let after = "    let count = 2;  \n";
    for mode in [
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
    ] {
        let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].base_words, vec!["1"]);
        assert_eq!(hunks[0].buffer_words, vec!["2"]);
    }

    // Case 3: interior horizontal spaces only
    let before = "let x = 1;\n";
    let after = "let x         = 1;\n";
    for mode in [WhitespaceDiffMode::None, WhitespaceDiffMode::TrimWhitespace] {
        let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
        assert_eq!(hunks.len(), 1);
    }
    for mode in [
        WhitespaceDiffMode::IgnoreWhitespace,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
    ] {
        let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
        assert!(hunks.is_empty(), "mode {mode:?} should hide Case 3");
    }

    // Case 4: interior spaces + code edit
    let before = "let total = price + tax;\n";
    let after = "let total   =   price + fee;\n";
    for mode in [
        WhitespaceDiffMode::IgnoreWhitespace,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
    ] {
        let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].base_words, vec!["tax"]);
        assert_eq!(hunks[0].buffer_words, vec!["fee"]);
    }

    // Case 5: single-line word join
    let before = "let foo bar = 1;\n";
    let after = "let foobar = 1;\n";
    for mode in [
        WhitespaceDiffMode::None,
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
    ] {
        let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
        assert_eq!(
            hunks.len(),
            1,
            "mode {mode:?} must preserve word boundaries"
        );
    }

    // Case 6: empty and whitespace-only blank lines
    let before = "fn a() {\n    return;\n}\n";
    let after = "fn a() {\n\n   \n    return;\n}\n";
    for mode in [
        WhitespaceDiffMode::None,
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
    ] {
        let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].buffer_rows, 1..3);
    }
    let (hunks, _, _) = run_case(
        Some(before),
        after,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        true,
        cx,
    )
    .await;
    assert!(hunks.is_empty());

    // Case 6b: reverse blank-line removal
    let case6b_before = "fn a() {}\n\n    \nfn b() {}\n";
    let case6b_after = "fn a() {}\nfn b() {}\n";
    for mode in [
        WhitespaceDiffMode::None,
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
    ] {
        let (hunks, _, _) = run_case(Some(case6b_before), case6b_after, mode, true, cx).await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].base_rows, 1..3);
        assert_eq!(hunks[0].buffer_rows, 1..1);
    }
    let (hunks, _, _) = run_case(
        Some(case6b_before),
        case6b_after,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        true,
        cx,
    )
    .await;
    assert!(hunks.is_empty());

    // Case 7: multi-line wrap without code edit
    let case7_before = "let result = compute(alpha, beta, gamma);\n";
    let case7_after = "let result = compute(\n    alpha,\n    beta,\n    gamma\n);\n";
    for mode in [
        WhitespaceDiffMode::None,
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
    ] {
        let (hunks, _, _) = run_case(Some(case7_before), case7_after, mode, true, cx).await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].base_rows, 0..1);
        assert_eq!(hunks[0].buffer_rows, 0..5);
    }
    let (hunks, _, _) = run_case(
        Some(case7_before),
        case7_after,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        true,
        cx,
    )
    .await;
    assert!(hunks.is_empty());

    // Case 7b: leading, interior tabs/spaces, and blank lines combined
    let before = "fn b() {\n    let x = 1;\n    let y = 2;\n}\n";
    let after = "\nfn b() {\n\t\tlet\tx=1;\n  \n\t\tlet y  =  2;\n}\n\n";
    let (hunks, _, _) = run_case(
        Some(before),
        after,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        true,
        cx,
    )
    .await;
    assert!(hunks.is_empty());

    // Case 8: multi-line word join
    for mode in [
        WhitespaceDiffMode::None,
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
    ] {
        let (hunks, _, _) = run_case(Some("foo\nbar\n"), "foobar\n", mode, true, cx).await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].base_rows, 0..2);
        assert_eq!(hunks[0].buffer_rows, 0..1);
        assert!(hunks[0].base_words.is_empty());
        assert!(hunks[0].buffer_words.is_empty());
    }
    let (hunks, _, _) = run_case(
        Some("foo\nbar\n"),
        "foobar\n",
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        true,
        cx,
    )
    .await;
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].base_rows, 0..2);
    assert_eq!(hunks[0].buffer_rows, 0..1);
    assert_eq!(hunks[0].base_words, vec!["foo", "bar"]);
    assert_eq!(hunks[0].buffer_words, vec!["foobar"]);

    // Case 9: multi-line wrap with code edit
    let before = "let result = compute(alpha, beta, gamma);\n";
    let after = "let result = compute(\n    alpha,\n    delta,\n    gamma\n);\n";
    for mode in [
        WhitespaceDiffMode::None,
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
    ] {
        let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].base_rows, 0..1);
        assert_eq!(hunks[0].buffer_rows, 0..5);
        assert!(hunks[0].base_words.is_empty());
        assert!(hunks[0].buffer_words.is_empty());
    }
    let (hunks, _, _) = run_case(
        Some(before),
        after,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        true,
        cx,
    )
    .await;
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].base_rows, 0..1);
    assert_eq!(hunks[0].buffer_rows, 0..5);
    assert_eq!(hunks[0].base_words, vec!["beta"]);
    assert_eq!(hunks[0].buffer_words, vec!["delta"]);

    let stage_whitespace_hunks =
        |base: &str, current: &str, cx: &mut gpui::TestAppContext| -> String {
            let buffer = Buffer::new(
                ReplicaId::LOCAL,
                BufferId::new(2).unwrap(),
                current.to_string(),
            );
            let buffer_snapshot = buffer.snapshot();
            let unstaged = cx.new(|cx| BufferDiff::new_with_base_text(base, &buffer_snapshot, cx));
            let _unstaged_view = open_settings_view(&unstaged, cx);
            cx.run_until_parked();
            let uncommitted = cx.new(|cx| {
                let mut diff = BufferDiff::new_with_base_text(base, &buffer_snapshot, cx);
                diff.set_secondary_diff(unstaged.clone(), cx);
                diff
            });
            let _uncommitted_view = open_settings_view(&uncommitted, cx);
            cx.run_until_parked();
            let unstaged_snapshot = unstaged.read_with(cx, |diff, cx| diff.snapshot(cx));
            let uncommitted_snapshot = uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
            let diff_hunks: Vec<_> = uncommitted_snapshot
                .view(WhitespaceDiffFilter::FollowSettings)
                .hunks(&buffer_snapshot)
                .collect();
            let (edits, _) = ready_views(
                &uncommitted_snapshot,
                &unstaged_snapshot,
                WhitespaceDiffFilter::FollowSettings,
            )
            .map(|(uncommitted, unstaged)| {
                IndexEditRequest {
                    uncommitted,
                    unstaged,
                    hunks: &diff_hunks,
                    buffer: &buffer_snapshot,
                    stage: true,
                    file_exists: true,
                }
                .compute()
            })
            .unwrap();
            let mut staged = base.to_string();
            for (range, replacement) in edits.unwrap().into_iter().rev() {
                staged.replace_range(range, &replacement);
            }
            staged
        };

    // Case 10: re-indented block containing one edited line
    let case10_before = "fn process() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\n";
    let case10_after =
        "fn process() {\n        let a = 1;\n        let b = 20;\n        let c = 3;\n}\n";
    let (hunks, _, _) = run_case(
        Some(case10_before),
        case10_after,
        WhitespaceDiffMode::None,
        true,
        cx,
    )
    .await;
    assert_eq!(hunks[0].base_rows, 1..4);
    assert_eq!(hunks[0].buffer_rows, 1..4);
    for mode in [
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
    ] {
        let (hunks, _, _) = run_case(Some(case10_before), case10_after, mode, true, cx).await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].base_rows, 2..3);
        assert_eq!(hunks[0].buffer_rows, 2..3);
        assert_eq!(hunks[0].base_words, vec!["2"]);
        assert_eq!(hunks[0].buffer_words, vec!["20"]);

        assert_eq!(
            stage_whitespace_hunks(case10_before, case10_after, cx),
            "fn process() {\n    let a = 1;\n        let b = 20;\n    let c = 3;\n}\n"
        );
    }

    // Case 11: line wrap adjacent to edited line
    let case11_before = "fn run() {\n    let x = foo(a, b);\n    let y = 10;\n}\n";
    let case11_after =
        "fn run() {\n    let x = foo(\n        a,\n        b\n    );\n    let y = 20;\n}\n";
    for mode in [
        WhitespaceDiffMode::None,
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
    ] {
        let (hunks, _, _) = run_case(Some(case11_before), case11_after, mode, true, cx).await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].base_rows, 1..3);
        assert_eq!(hunks[0].buffer_rows, 1..6);
    }
    let (hunks, snapshot, buffer_snapshot) = run_case(
        Some(case11_before),
        case11_after,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        true,
        cx,
    )
    .await;
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].base_rows, 2..3);
    assert_eq!(hunks[0].buffer_rows, 5..6);
    assert_eq!(hunks[0].base_words, vec!["10"]);
    assert_eq!(hunks[0].buffer_words, vec!["20"]);
    let alignment = snapshot
        .view(WhitespaceDiffFilter::FollowSettings)
        .alignment_hunks()
        .iter()
        .map(|hunk| {
            let base_rope = Rope::from(case11_before);
            (
                base_rope.offset_to_point(hunk.diff_base_byte_range.start)
                    ..base_rope.offset_to_point(hunk.diff_base_byte_range.end),
                hunk.buffer_range.to_point(&buffer_snapshot),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        alignment,
        vec![
            (
                Point::new(1, 0)..Point::new(2, 0),
                Point::new(1, 0)..Point::new(5, 0),
            ),
            (
                Point::new(2, 0)..Point::new(3, 0),
                Point::new(5, 0)..Point::new(6, 0),
            ),
        ]
    );
    assert_eq!(
        snapshot
            .view(WhitespaceDiffFilter::FollowSettings)
            .patch_for_buffer_range(Point::new(0, 0)..=Point::new(6, 0), &buffer_snapshot)
            .edits()
            .len(),
        2
    );
    assert_eq!(
        stage_whitespace_hunks(case11_before, case11_after, cx),
        "fn run() {\n    let x = foo(a, b);\n    let y = 20;\n}\n"
    );

    // Case 12: reflow across raw hunk boundary
    let case12_before = "f(x,\n  x,\n  y);\n";
    let case12_after = "f(\n  x,\n  x, y);\n";
    for mode in [
        WhitespaceDiffMode::None,
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
    ] {
        let (hunks, _, _) = run_case(Some(case12_before), case12_after, mode, true, cx).await;
        assert_eq!(hunks.len(), 2);
    }
    let (hunks, _, _) = run_case(
        Some(case12_before),
        case12_after,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        true,
        cx,
    )
    .await;
    assert!(hunks.is_empty());

    // Case 13a & 13b: pure insertion & deletion next to a hidden wrap
    let case13_unwrapped = "f(a, b);\nend();\n";
    let case13_wrapped = "f(\n  a, b\n);\ncheck();\nend();\n";
    for mode in [
        WhitespaceDiffMode::None,
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
    ] {
        let (hunks, _, _) = run_case(Some(case13_unwrapped), case13_wrapped, mode, true, cx).await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].base_rows, 0..1);
        assert_eq!(hunks[0].buffer_rows, 0..4);

        let (hunks_rev, _, _) =
            run_case(Some(case13_wrapped), case13_unwrapped, mode, true, cx).await;
        assert_eq!(hunks_rev.len(), 1);
        assert_eq!(hunks_rev[0].base_rows, 0..4);
        assert_eq!(hunks_rev[0].buffer_rows, 0..1);
    }
    let (hunks_13a, snapshot_13a, buffer_snapshot_13a) = run_case(
        Some(case13_unwrapped),
        case13_wrapped,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        true,
        cx,
    )
    .await;
    assert_eq!(hunks_13a.len(), 1);
    assert_eq!(hunks_13a[0].base_rows, 1..1);
    assert_eq!(hunks_13a[0].buffer_rows, 3..4);
    assert!(hunks_13a[0].buffer_words.is_empty());
    let alignment_13a = snapshot_13a
        .view(WhitespaceDiffFilter::FollowSettings)
        .alignment_hunks()
        .iter()
        .map(|hunk| {
            let base_rope = Rope::from(case13_unwrapped);
            (
                base_rope.offset_to_point(hunk.diff_base_byte_range.start)
                    ..base_rope.offset_to_point(hunk.diff_base_byte_range.end),
                hunk.buffer_range.to_point(&buffer_snapshot_13a),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        alignment_13a,
        vec![
            (
                Point::new(0, 0)..Point::new(1, 0),
                Point::new(0, 0)..Point::new(3, 0),
            ),
            (
                Point::new(1, 0)..Point::new(1, 0),
                Point::new(3, 0)..Point::new(4, 0),
            ),
        ]
    );
    assert_eq!(
        snapshot_13a
            .view(WhitespaceDiffFilter::FollowSettings)
            .patch_for_buffer_range(Point::new(0, 0)..=Point::new(4, 0), &buffer_snapshot_13a)
            .edits()
            .len(),
        2
    );
    assert_eq!(
        stage_whitespace_hunks(case13_unwrapped, case13_wrapped, cx),
        "f(a, b);\ncheck();\nend();\n"
    );

    let (hunks_13b, _, _) = run_case(
        Some(case13_wrapped),
        case13_unwrapped,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        true,
        cx,
    )
    .await;
    assert_eq!(hunks_13b.len(), 1);
    assert_eq!(hunks_13b[0].base_rows, 3..4);
    assert_eq!(hunks_13b[0].buffer_rows, 1..1);
    assert!(hunks_13b[0].base_words.is_empty());
    assert_eq!(
        stage_whitespace_hunks(case13_wrapped, case13_unwrapped, cx),
        "f(\n  a, b\n);\nend();\n"
    );

    // Case 14: tabs + multi-byte UTF-8 + word_diff_enabled = false
    let case14_before = "\tlet café = 1;\t\n";
    let case14_after = "    let café = 2;  \n";
    let (hunks, _, _) = run_case(
        Some(case14_before),
        case14_after,
        WhitespaceDiffMode::TrimWhitespace,
        true,
        cx,
    )
    .await;
    assert_eq!(hunks[0].base_words, vec!["1"]);
    assert_eq!(hunks[0].buffer_words, vec!["2"]);
    for mode in [
        WhitespaceDiffMode::None,
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
    ] {
        let (hunks_no_words, _, _) =
            run_case(Some(case14_before), case14_after, mode, false, cx).await;
        assert_eq!(hunks_no_words.len(), 1);
        assert!(hunks_no_words[0].base_words.is_empty());
        assert!(hunks_no_words[0].buffer_words.is_empty());
    }

    // Case 15a & 15b: empty created / deleted files
    for mode in [
        WhitespaceDiffMode::None,
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
    ] {
        let (created_hunks, created_snapshot, created_buffer_snapshot) =
            run_case(None, "", mode, true, cx).await;
        assert_eq!(created_hunks.len(), 1);
        assert_eq!(created_hunks[0].base_rows, 0..0);
        assert_eq!(created_hunks[0].buffer_rows, 0..0);
        assert!(!created_snapshot.is_empty());
        assert!(
            !created_snapshot
                .view(WhitespaceDiffFilter::FollowSettings)
                .is_empty()
        );
        let resolved_created: Vec<_> = created_snapshot
            .view(WhitespaceDiffFilter::FollowSettings)
            .hunks(&created_buffer_snapshot)
            .collect();
        assert_eq!(resolved_created.len(), 1);
        assert!(resolved_created[0].is_created_file());

        let (deleted_hunks, deleted_snapshot, _) = run_case(Some(""), "", mode, true, cx).await;
        assert!(deleted_hunks.is_empty());
        assert!(deleted_snapshot.is_empty());
        assert!(
            deleted_snapshot
                .view(WhitespaceDiffFilter::FollowSettings)
                .is_empty()
        );
    }
}

#[gpui::test]
async fn test_whitespace_diff_cache_reuse_and_dual_invalidation(cx: &mut gpui::TestAppContext) {
    use gpui::BorrowAppContext as _;
    use settings::SettingsStore;

    cx.update(|cx| {
        let store = SettingsStore::new(cx, &settings::default_settings());
        cx.set_global(store);
    });

    let base_text = "    println!(\"hello\");\n";
    let buffer_text = "      println!(\"hello\");  \n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        buffer_text.to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let diff = cx.new(|cx| BufferDiff::new(&buffer_snapshot, None, None, cx));
    let _diff_view = open_settings_view(&diff, cx);
    cx.run_until_parked();

    let changed_events = Arc::new(std::sync::Mutex::new(Vec::<DiffChanged>::new()));
    diff.update(cx, |_, cx| {
        let changed_events = changed_events.clone();
        cx.subscribe(&diff, move |_, _, event, _| {
            if let BufferDiffEvent::DiffChanged(changed) = event {
                changed_events.lock().unwrap().push(changed.clone());
            }
        })
        .detach();
    });

    diff.update(cx, |diff, cx| {
        diff.set_base_text(Some(Arc::from(base_text)), buffer_snapshot.clone(), cx)
    })
    .await;
    cx.run_until_parked();
    assert_eq!(
        diff.read_with(cx, |diff, cx| diff
            .snapshot(cx)
            .hunks(&buffer_snapshot)
            .count()),
        1
    );

    changed_events.lock().unwrap().clear();

    // Switching to TrimWhitespace reuses raw hunks and still fires DiffChanged for filtered hunks.
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(r#"{"whitespace_diff_mode": "trim_whitespace"}"#, cx)
                .unwrap();
        });
    });
    diff.update(cx, |diff, cx| {
        diff.recalculate_diff_sync(&buffer_snapshot, cx);
    });
    cx.run_until_parked();

    {
        let events = changed_events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].changed_range.is_some());
        assert!(events[0].base_text_changed_range.is_some());
    }
    let snapshot = diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    assert_eq!(snapshot.hunks(&buffer_snapshot).count(), 1);
    assert_eq!(
        snapshot
            .view(WhitespaceDiffFilter::FollowSettings)
            .hunks(&buffer_snapshot)
            .count(),
        0
    );

    // Switching back to None reuses raw hunks again and fires DiffChanged so diff views restore excerpts.
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(r#"{"whitespace_diff_mode": "none"}"#, cx)
                .unwrap();
        });
    });
    diff.update(cx, |diff, cx| {
        diff.recalculate_diff_sync(&buffer_snapshot, cx);
    });
    cx.run_until_parked();

    {
        let events = changed_events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert!(events[1].changed_range.is_some());
        assert!(events[1].base_text_changed_range.is_some());
    }
    let snapshot = diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    assert_eq!(
        snapshot
            .view(WhitespaceDiffFilter::FollowSettings)
            .hunks(&buffer_snapshot)
            .count(),
        1
    );

    // Toggling word_diff_enabled invalidates cached hunks and updates word diffs.
    let word_buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(2).unwrap(),
        "let count = 2;\n".to_string(),
    );
    let word_snapshot = word_buffer.snapshot();
    let word_diff = cx.new(|cx| BufferDiff::new(&word_snapshot, None, None, cx));
    let _word_diff_view = open_settings_view(&word_diff, cx);
    cx.run_until_parked();
    let word_events = Arc::new(std::sync::Mutex::new(Vec::<DiffChanged>::new()));
    word_diff.update(cx, |_, cx| {
        let word_events = word_events.clone();
        cx.subscribe(&word_diff, move |_, _, event, _| {
            if let BufferDiffEvent::DiffChanged(changed) = event {
                word_events.lock().unwrap().push(changed.clone());
            }
        })
        .detach();
    });
    word_diff
        .update(cx, |diff, cx| {
            diff.set_base_text(
                Some(Arc::from("let count = 1;\n")),
                word_snapshot.clone(),
                cx,
            )
        })
        .await;
    cx.run_until_parked();
    assert_eq!(
        word_diff
            .read_with(cx, |diff, cx| diff
                .snapshot(cx)
                .hunks(&word_snapshot)
                .next()
                .unwrap()
                .buffer_word_diffs)
            .len(),
        1
    );

    word_events.lock().unwrap().clear();
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(r#"{"word_diff_enabled": false}"#, cx)
                .unwrap();
        });
    });
    word_diff.update(cx, |diff, cx| {
        diff.recalculate_diff_sync(&word_snapshot, cx);
    });
    cx.run_until_parked();
    {
        let events = word_events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].changed_range.is_some());
        assert!(events[0].base_text_changed_range.is_some());
    }
    assert!(
        word_diff
            .read_with(cx, |diff, cx| diff
                .snapshot(cx)
                .hunks(&word_snapshot)
                .next()
                .unwrap()
                .buffer_word_diffs)
            .is_empty()
    );
}

/// A whitespace mode in the settings costs nothing until a view shows it: the
/// diff computes the mode only while a view that follows settings is open.
#[gpui::test]
async fn test_settings_mode_is_computed_only_while_a_view_shows_it(cx: &mut gpui::TestAppContext) {
    use settings::SettingsStore;

    cx.update(|cx| {
        let mut store = SettingsStore::new(cx, &settings::default_settings());
        store
            .set_user_settings(
                r#"{"whitespace_diff_mode": "ignore_whitespace_and_empty_lines"}"#,
                cx,
            )
            .unwrap();
        cx.set_global(store);
    });
    let mode = WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        "      foo();  \n".to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let diff = cx.new(|cx| BufferDiff::new(&buffer_snapshot, None, None, cx));
    diff.update(cx, |diff, cx| {
        diff.set_base_text(Some(Arc::from("    foo();\n")), buffer_snapshot.clone(), cx)
    })
    .await;
    cx.run_until_parked();
    let shown_hunk_count = |cx: &mut gpui::TestAppContext| {
        diff.read_with(cx, |diff, cx| {
            let snapshot = diff.snapshot(cx);
            assert_eq!(snapshot.whitespace_diff_mode(), mode);
            (
                snapshot.has_whitespace_diff_mode(mode),
                snapshot
                    .view(WhitespaceDiffFilter::FollowSettings)
                    .hunks(&buffer_snapshot)
                    .count(),
            )
        })
    };
    assert_eq!(
        shown_hunk_count(cx),
        (false, 1),
        "no view is open, so the diff holds only the exact hunk"
    );

    let diff_view = open_settings_view(&diff, cx);
    cx.run_until_parked();
    assert_eq!(shown_hunk_count(cx), (true, 0));

    drop(diff_view);
    diff.update(cx, |diff, cx| {
        diff.recalculate_diff_sync(&buffer_snapshot, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        shown_hunk_count(cx),
        (false, 1),
        "the diff stops computing the mode once its view closes"
    );
}

#[gpui::test]
async fn test_ignore_whitespace_and_empty_lines_token_insert_delete_and_alignment(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::BorrowAppContext as _;
    use settings::SettingsStore;

    cx.update(|cx| {
        let store = SettingsStore::new(cx, &settings::default_settings());
        cx.set_global(store);
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(
                    r#"{"whitespace_diff_mode": "ignore_whitespace_and_empty_lines"}"#,
                    cx,
                )
                .unwrap();
        });
    });

    // Pure token insertion and deletion on line 5 must stay strictly 5..6 -> 5..6.
    let base_lines = "\
line0();
line1();
line2();
line3();
line4();
let x = foo(a);
line6();
line7();
";
    let inserted_token_lines = "\
line0();
line1();
line2();
line3();
line4();
let x = foo(a, b);
line6();
line7();
";
    let insert_buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        inserted_token_lines.to_string(),
    );
    let insert_snapshot = insert_buffer.snapshot();
    let insert_diff = cx.new(|cx| BufferDiff::new_with_base_text(base_lines, &insert_snapshot, cx));
    let _insert_diff_view = open_settings_view(&insert_diff, cx);
    cx.run_until_parked();
    let insert_hunks: Vec<_> = insert_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .view(WhitespaceDiffFilter::FollowSettings)
            .hunks(&insert_snapshot)
            .collect()
    });
    assert_eq!(insert_hunks.len(), 1);
    assert_eq!(
        insert_hunks[0].buffer_range.to_point(&insert_snapshot),
        Point::new(5, 0)..Point::new(6, 0)
    );
    let base_rope = Rope::from(base_lines);
    assert_eq!(
        base_rope.offset_to_point(insert_hunks[0].diff_base_byte_range.start)
            ..base_rope.offset_to_point(insert_hunks[0].diff_base_byte_range.end),
        Point::new(5, 0)..Point::new(6, 0)
    );

    let deleted_token_buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(2).unwrap(),
        base_lines.to_string(),
    );
    let deleted_token_snapshot = deleted_token_buffer.snapshot();
    let deleted_token_diff = cx.new(|cx| {
        BufferDiff::new_with_base_text(inserted_token_lines, &deleted_token_snapshot, cx)
    });
    let _deleted_token_diff_view = open_settings_view(&deleted_token_diff, cx);
    cx.run_until_parked();
    let delete_hunks: Vec<_> = deleted_token_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .view(WhitespaceDiffFilter::FollowSettings)
            .hunks(&deleted_token_snapshot)
            .collect()
    });
    assert_eq!(delete_hunks.len(), 1);
    assert_eq!(
        delete_hunks[0]
            .buffer_range
            .to_point(&deleted_token_snapshot),
        Point::new(5, 0)..Point::new(6, 0)
    );

    // Visible pure insertion and deletion immediately above a hidden wrap stay separate in alignment.
    let before_insert = "f(a, b);\nend();\n";
    let after_insert = "check();\nf(\n  a, b\n);\nend();\n";
    let insert_above_buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(3).unwrap(),
        after_insert.to_string(),
    );
    let insert_above_snapshot = insert_above_buffer.snapshot();
    let insert_above_diff =
        cx.new(|cx| BufferDiff::new_with_base_text(before_insert, &insert_above_snapshot, cx));
    let _insert_above_diff_view = open_settings_view(&insert_above_diff, cx);
    cx.run_until_parked();
    let diff_snapshot = insert_above_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let edits = diff_snapshot
        .view(WhitespaceDiffFilter::FollowSettings)
        .patch_for_buffer_range(Point::new(0, 0)..=Point::new(5, 0), &insert_above_snapshot);
    assert_eq!(edits.edits().len(), 2);
    assert_eq!(
        diff_snapshot
            .view(WhitespaceDiffFilter::FollowSettings)
            .buffer_point_to_base_text_range(Point::new(0, 0), &insert_above_snapshot),
        Point::new(0, 0)..Point::new(0, 0)
    );

    // Hidden wrap with changed leading indentation (spaces and tabs) stays separate too.
    for indented_after in [
        "check();\n  f(\n  a, b\n);\nend();\n",
        "check();\n\tf(\n\t\ta, b\n\t);\nend();\n",
    ] {
        let indented_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(11).unwrap(),
            indented_after.to_string(),
        );
        let indented_snapshot = indented_buffer.snapshot();
        let indented_diff =
            cx.new(|cx| BufferDiff::new_with_base_text(before_insert, &indented_snapshot, cx));
        let _indented_diff_view = open_settings_view(&indented_diff, cx);
        cx.run_until_parked();
        let indented_diff_snapshot = indented_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
        let indented_edits = indented_diff_snapshot
            .view(WhitespaceDiffFilter::FollowSettings)
            .patch_for_buffer_range(Point::new(0, 0)..=Point::new(5, 0), &indented_snapshot);
        assert_eq!(indented_edits.edits().len(), 2);
        let base_edits = indented_diff_snapshot
            .view(WhitespaceDiffFilter::FollowSettings)
            .patch_for_base_text_range(Point::new(0, 0)..=Point::new(2, 0), &indented_snapshot);
        assert_eq!(base_edits.edits().len(), 2);
    }

    // Hidden blank line below a visible multi-row replacement stays separate too.
    let before_blank_below = "a();\nb();\nend();\n";
    let after_blank_below = "ab();\n\nend();\n";
    let blank_below_buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(12).unwrap(),
        after_blank_below.to_string(),
    );
    let blank_below_snapshot = blank_below_buffer.snapshot();
    let blank_below_diff =
        cx.new(|cx| BufferDiff::new_with_base_text(before_blank_below, &blank_below_snapshot, cx));
    let _blank_below_diff_view = open_settings_view(&blank_below_diff, cx);
    cx.run_until_parked();
    let blank_below_snap = blank_below_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    assert_eq!(
        blank_below_snap
            .view(WhitespaceDiffFilter::FollowSettings)
            .patch_for_buffer_range(Point::new(0, 0)..=Point::new(3, 0), &blank_below_snapshot)
            .edits()
            .len(),
        2
    );
    assert_eq!(
        blank_below_snap
            .view(WhitespaceDiffFilter::FollowSettings)
            .patch_for_base_text_range(Point::new(0, 0)..=Point::new(3, 0), &blank_below_snapshot)
            .edits()
            .len(),
        2
    );

    let before_delete = "check();\nf(a, b);\nend();\n";
    let after_delete = "f(\n  a, b\n);\nend();\n";
    let delete_above_buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(4).unwrap(),
        after_delete.to_string(),
    );
    let delete_above_snapshot = delete_above_buffer.snapshot();
    let delete_above_diff =
        cx.new(|cx| BufferDiff::new_with_base_text(before_delete, &delete_above_snapshot, cx));
    let _delete_above_diff_view = open_settings_view(&delete_above_diff, cx);
    cx.run_until_parked();
    let delete_snapshot = delete_above_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let delete_edits = delete_snapshot
        .view(WhitespaceDiffFilter::FollowSettings)
        .patch_for_base_text_range(Point::new(0, 0)..=Point::new(3, 0), &delete_above_snapshot);
    assert_eq!(delete_edits.edits().len(), 2);

    // Touching non-empty hunk and pure-deletion hunk separated by a hidden blank line stay independent.
    let head = "foo(1)\n\nlet b = 2;\nc = 3;\n";
    let worktree = "bar(1)\nc = 3;\n";
    let touching_buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(5).unwrap(),
        worktree.to_string(),
    );
    let touching_snapshot = touching_buffer.snapshot();
    let unstaged = cx.new(|cx| BufferDiff::new_with_base_text(head, &touching_snapshot, cx));
    let _unstaged_view = open_settings_view(&unstaged, cx);
    cx.run_until_parked();
    let uncommitted = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head, &touching_snapshot, cx);
        diff.set_secondary_diff(unstaged.clone(), cx);
        diff
    });
    let _uncommitted_view = open_settings_view(&uncommitted, cx);
    cx.run_until_parked();
    let unstaged_snap = unstaged.read_with(cx, |diff, cx| diff.snapshot(cx));
    let uncommitted_snap = uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
    let visible_hunks: Vec<_> = uncommitted_snap
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks(&touching_snapshot)
        .collect();
    assert_eq!(visible_hunks.len(), 2);
    assert_eq!(visible_hunks[0].diff_base_byte_range, 0..7);
    assert_eq!(visible_hunks[1].diff_base_byte_range, 8..19);
    assert_eq!(
        visible_hunks[0].secondary_status,
        DiffHunkSecondaryStatus::HasSecondaryHunk
    );
    assert_eq!(
        visible_hunks[1].secondary_status,
        DiffHunkSecondaryStatus::HasSecondaryHunk
    );

    // Once Hunk 0 is staged (leaving only Hunk 1 in unstaged), secondary statuses stay exact.
    let staged_hunk0_index = "bar(1)\n\nlet b = 2;\nc = 3;\n";
    let unstaged_after_0 =
        cx.new(|cx| BufferDiff::new_with_base_text(staged_hunk0_index, &touching_snapshot, cx));
    let _unstaged_after_0_view = open_settings_view(&unstaged_after_0, cx);
    cx.run_until_parked();
    let uncommitted_after_0 = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head, &touching_snapshot, cx);
        diff.set_secondary_diff(unstaged_after_0.clone(), cx);
        diff
    });
    let _uncommitted_after_0_view = open_settings_view(&uncommitted_after_0, cx);
    cx.run_until_parked();
    let unstaged_after_0_snap = unstaged_after_0.read_with(cx, |diff, cx| diff.snapshot(cx));
    let uncommitted_after_0_snap = uncommitted_after_0.read_with(cx, |diff, cx| diff.snapshot(cx));
    let after_0_hunks: Vec<_> = uncommitted_after_0_snap
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks(&touching_snapshot)
        .collect();
    assert_eq!(after_0_hunks.len(), 2);
    assert_eq!(
        after_0_hunks[0].secondary_status,
        DiffHunkSecondaryStatus::NoSecondaryHunk
    );
    assert_eq!(
        after_0_hunks[1].secondary_status,
        DiffHunkSecondaryStatus::HasSecondaryHunk
    );

    fn apply_index_edits(text: &str, edits: &[(Range<usize>, Arc<str>)]) -> String {
        let mut out = text.to_string();
        for (range, replacement) in edits.iter().rev() {
            out.replace_range(range.clone(), replacement);
        }
        out
    }

    // Unstaging Hunk 0 must preserve the hidden deleted blank line in the index.
    let (unstage_deleted_blank_edits, _) = ready_views(
        &uncommitted_after_0_snap,
        &unstaged_after_0_snap,
        WhitespaceDiffFilter::FollowSettings,
    )
    .map(|(uncommitted, unstaged)| {
        IndexEditRequest {
            uncommitted,
            unstaged,
            hunks: &after_0_hunks[0..1],
            buffer: &touching_snapshot,
            stage: false,
            file_exists: true,
        }
        .compute()
    })
    .unwrap();
    assert_eq!(
        apply_index_edits(staged_hunk0_index, &unstage_deleted_blank_edits.unwrap()),
        head
    );

    // Unstaging Hunk 0 must also preserve row 0's newline when worktree added a hidden blank line.
    let added_blank_head = "foo(1)\nlet b = 2;\nc = 3;\n";
    let added_blank_index = "bar(1)\nlet b = 2;\nc = 3;\n";
    let added_blank_worktree = "bar(1)\n\nlet b = 2;\nc = 3;\n";
    let added_blank_buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(13).unwrap(),
        added_blank_worktree.to_string(),
    );
    let added_blank_snapshot = added_blank_buffer.snapshot();
    let added_blank_unstaged =
        cx.new(|cx| BufferDiff::new_with_base_text(added_blank_index, &added_blank_snapshot, cx));
    let _added_blank_unstaged_view = open_settings_view(&added_blank_unstaged, cx);
    cx.run_until_parked();
    let added_blank_uncommitted = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(added_blank_head, &added_blank_snapshot, cx);
        diff.set_secondary_diff(added_blank_unstaged.clone(), cx);
        diff
    });
    let _added_blank_uncommitted_view = open_settings_view(&added_blank_uncommitted, cx);
    cx.run_until_parked();
    let added_blank_unstaged_snap =
        added_blank_unstaged.read_with(cx, |diff, cx| diff.snapshot(cx));
    let added_blank_uncommitted_snap =
        added_blank_uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
    let added_blank_hunks: Vec<_> = added_blank_uncommitted_snap
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks(&added_blank_snapshot)
        .collect();
    let (unstage_added_blank_edits, _) = ready_views(
        &added_blank_uncommitted_snap,
        &added_blank_unstaged_snap,
        WhitespaceDiffFilter::FollowSettings,
    )
    .map(|(uncommitted, unstaged)| {
        IndexEditRequest {
            uncommitted,
            unstaged,
            hunks: &added_blank_hunks[0..1],
            buffer: &added_blank_snapshot,
            stage: false,
            file_exists: true,
        }
        .compute()
    })
    .unwrap();
    assert_eq!(
        apply_index_edits(added_blank_index, &unstage_added_blank_edits.unwrap()),
        added_blank_head
    );

    // Base text projection for Hunk 0 (0..7) must not pull in Hunk 1 (8..19).
    assert_eq!(
        unstaged_snap
            .view(WhitespaceDiffFilter::FollowSettings)
            .base_text_range_for_buffer_range(
                visible_hunks[0].buffer_range.clone(),
                &touching_snapshot
            ),
        0..7
    );
    // Base text projection for Hunk 1 (7..7) must not pull in Hunk 0 (0..7).
    assert_eq!(
        unstaged_snap
            .view(WhitespaceDiffFilter::FollowSettings)
            .base_text_range_for_buffer_range(
                visible_hunks[1].buffer_range.clone(),
                &touching_snapshot
            ),
        8..19
    );
    let (edits_0, _) = ready_views(
        &uncommitted_snap,
        &unstaged_snap,
        WhitespaceDiffFilter::FollowSettings,
    )
    .map(|(uncommitted, unstaged)| {
        IndexEditRequest {
            uncommitted,
            unstaged,
            hunks: &visible_hunks[0..1],
            buffer: &touching_snapshot,
            stage: true,
            file_exists: true,
        }
        .compute()
    })
    .unwrap();
    assert_eq!(edits_0.unwrap(), vec![(0..7, Arc::from("bar(1)\n"))]);

    let (edits_1, _) = ready_views(
        &uncommitted_snap,
        &unstaged_snap,
        WhitespaceDiffFilter::FollowSettings,
    )
    .map(|(uncommitted, unstaged)| {
        IndexEditRequest {
            uncommitted,
            unstaged,
            hunks: &visible_hunks[1..2],
            buffer: &touching_snapshot,
            stage: true,
            file_exists: true,
        }
        .compute()
    })
    .unwrap();
    assert_eq!(edits_1.unwrap(), vec![(8..19, Arc::from(""))]);

    // Whole-file mark_all_hunks_pending and suppress_all_hunks_pending mark narrowed whitespace hunks too.
    let case10_head = "fn process() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\n";
    let case10_worktree =
        "fn process() {\n        let a = 1;\n        let b = 20;\n        let c = 3;\n}\n";
    let case10_buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(6).unwrap(),
        case10_worktree.to_string(),
    );
    let case10_snapshot = case10_buffer.snapshot();
    let case10_unstaged =
        cx.new(|cx| BufferDiff::new_with_base_text(case10_head, &case10_snapshot, cx));
    let _case10_unstaged_view = open_settings_view(&case10_unstaged, cx);
    cx.run_until_parked();
    let case10_uncommitted = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(case10_head, &case10_snapshot, cx);
        diff.set_secondary_diff(case10_unstaged.clone(), cx);
        diff
    });
    let _case10_uncommitted_view = open_settings_view(&case10_uncommitted, cx);
    cx.run_until_parked();
    case10_uncommitted.update(cx, |diff, cx| {
        diff.mark_all_hunks_pending(true, &case10_snapshot, cx);
    });
    let narrowed = case10_uncommitted.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .view(WhitespaceDiffFilter::FollowSettings)
            .hunks(&case10_snapshot)
            .next()
            .unwrap()
    });
    assert_eq!(
        narrowed.secondary_status,
        DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
    );
    case10_unstaged.update(cx, |diff, cx| {
        diff.suppress_all_hunks_pending(&case10_snapshot, cx);
    });
    assert_eq!(
        case10_unstaged.read_with(cx, |diff, cx| {
            diff.snapshot(cx)
                .view(WhitespaceDiffFilter::FollowSettings)
                .hunks(&case10_snapshot)
                .count()
        }),
        0
    );
}

#[gpui::test]
async fn test_ignore_whitespace_leading_touching_pending_and_eof_monotonicity(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::BorrowAppContext as _;
    use settings::SettingsStore;

    fn apply_index_edits(text: &str, edits: &[(Range<usize>, Arc<str>)]) -> String {
        let mut out = text.to_string();
        for (range, replacement) in edits.iter().rev() {
            out.replace_range(range.clone(), replacement);
        }
        out
    }

    cx.update(|cx| {
        let store = SettingsStore::new(cx, &settings::default_settings());
        cx.set_global(store);
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(
                    r#"{"whitespace_diff_mode": "ignore_whitespace_and_empty_lines"}"#,
                    cx,
                )
                .unwrap();
        });
    });

    // Leading pure-deletion hunk (0..0) touching visible hunk (0..13).
    let head = "let a = 1;\n\nprefix(foo);\nc = 3;\n";
    let worktree = "prefix(bar);\nc = 3;\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();
    let unstaged = cx.new(|cx| BufferDiff::new_with_base_text(head, &snapshot, cx));
    let _unstaged_view = open_settings_view(&unstaged, cx);
    cx.run_until_parked();
    let uncommitted = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head, &snapshot, cx);
        diff.set_secondary_diff(unstaged.clone(), cx);
        diff
    });
    let _uncommitted_view = open_settings_view(&uncommitted, cx);
    cx.run_until_parked();
    let unstaged_snap = unstaged.read_with(cx, |diff, cx| diff.snapshot(cx));
    let uncommitted_snap = uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
    let visible_hunks: Vec<_> = uncommitted_snap
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks(&snapshot)
        .collect();
    assert_eq!(visible_hunks.len(), 2);
    assert_eq!(visible_hunks[0].buffer_range.to_offset(&snapshot), 0..0);
    assert_eq!(visible_hunks[0].diff_base_byte_range, 0..11);
    assert_eq!(
        visible_hunks[0].secondary_status,
        DiffHunkSecondaryStatus::HasSecondaryHunk
    );
    assert_eq!(visible_hunks[1].buffer_range.to_offset(&snapshot), 0..13);
    assert_eq!(visible_hunks[1].diff_base_byte_range, 12..25);
    assert_eq!(
        visible_hunks[1].secondary_status,
        DiffHunkSecondaryStatus::HasSecondaryHunk
    );

    let (stage_0, _) = ready_views(
        &uncommitted_snap,
        &unstaged_snap,
        WhitespaceDiffFilter::FollowSettings,
    )
    .map(|(uncommitted, unstaged)| {
        IndexEditRequest {
            uncommitted,
            unstaged,
            hunks: &visible_hunks[0..1],
            buffer: &snapshot,
            stage: true,
            file_exists: true,
        }
        .compute()
    })
    .unwrap();
    let staged_0_index = apply_index_edits(head, &stage_0.unwrap());
    assert_eq!(staged_0_index, "\nprefix(foo);\nc = 3;\n");

    // Unstaging Hunk 0 from `staged_0_index` must reconstruct HEAD without duplicating `\n`.
    let unstaged_after_0 =
        cx.new(|cx| BufferDiff::new_with_base_text(&staged_0_index, &snapshot, cx));
    let _unstaged_after_0_view = open_settings_view(&unstaged_after_0, cx);
    cx.run_until_parked();
    let uncommitted_after_0 = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head, &snapshot, cx);
        diff.set_secondary_diff(unstaged_after_0.clone(), cx);
        diff
    });
    let _uncommitted_after_0_view = open_settings_view(&uncommitted_after_0, cx);
    cx.run_until_parked();
    let unstaged_after_0_snap = unstaged_after_0.read_with(cx, |diff, cx| diff.snapshot(cx));
    let uncommitted_after_0_snap = uncommitted_after_0.read_with(cx, |diff, cx| diff.snapshot(cx));
    let after_0_hunks: Vec<_> = uncommitted_after_0_snap
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks(&snapshot)
        .collect();
    assert_eq!(
        after_0_hunks[0].secondary_status,
        DiffHunkSecondaryStatus::NoSecondaryHunk
    );
    assert_eq!(
        after_0_hunks[1].secondary_status,
        DiffHunkSecondaryStatus::HasSecondaryHunk
    );
    let (unstage_0, _) = ready_views(
        &uncommitted_after_0_snap,
        &unstaged_after_0_snap,
        WhitespaceDiffFilter::FollowSettings,
    )
    .map(|(uncommitted, unstaged)| {
        IndexEditRequest {
            uncommitted,
            unstaged,
            hunks: &after_0_hunks[0..1],
            buffer: &snapshot,
            stage: false,
            file_exists: true,
        }
        .compute()
    })
    .unwrap();
    assert_eq!(
        apply_index_edits(&staged_0_index, &unstage_0.unwrap()),
        head
    );

    let (stage_1, _) = ready_views(
        &uncommitted_snap,
        &unstaged_snap,
        WhitespaceDiffFilter::FollowSettings,
    )
    .map(|(uncommitted, unstaged)| {
        IndexEditRequest {
            uncommitted,
            unstaged,
            hunks: &visible_hunks[1..2],
            buffer: &snapshot,
            stage: true,
            file_exists: true,
        }
        .compute()
    })
    .unwrap();
    assert_eq!(
        apply_index_edits(head, &stage_1.unwrap()),
        "let a = 1;\n\nprefix(bar);\nc = 3;\n"
    );

    // `set_pending_hunks` must not evict non-overlapping adjacent touching pending hunks.
    for order in [&[0usize, 1usize][..], &[1, 0]] {
        let mut snapshot_copy = uncommitted_snap.clone();
        for &index in order {
            let hunk = &visible_hunks[index];
            let (_, pending) = ready_views(
                &snapshot_copy,
                &unstaged_snap,
                WhitespaceDiffFilter::FollowSettings,
            )
            .map(|(uncommitted, unstaged)| {
                IndexEditRequest {
                    uncommitted,
                    unstaged,
                    hunks: std::slice::from_ref(hunk),
                    buffer: &snapshot,
                    stage: true,
                    file_exists: true,
                }
                .compute()
            })
            .unwrap();
            snapshot_copy = uncommitted.update(cx, |diff, cx| {
                diff.set_pending_hunks(&pending, &snapshot, cx);
                diff.snapshot(cx)
            });
        }
        let pending_hunks: Vec<_> = snapshot_copy
            .view(WhitespaceDiffFilter::FollowSettings)
            .hunks(&snapshot)
            .collect();
        assert_eq!(
            pending_hunks[0].secondary_status,
            DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
        );
        assert_eq!(
            pending_hunks[1].secondary_status,
            DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
        );
    }

    // Same `set_pending_hunks` non-eviction guarantee for trailing pure deletion (7..7 after 0..7).
    let trailing_head = "foo(1)\n\nlet b = 2;\nc = 3;\n";
    let trailing_worktree = "bar(1)\nc = 3;\n";
    let trailing_buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(2).unwrap(),
        trailing_worktree.to_string(),
    );
    let trailing_snapshot = trailing_buffer.snapshot();
    let trailing_unstaged =
        cx.new(|cx| BufferDiff::new_with_base_text(trailing_head, &trailing_snapshot, cx));
    let _trailing_unstaged_view = open_settings_view(&trailing_unstaged, cx);
    cx.run_until_parked();
    let trailing_uncommitted = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(trailing_head, &trailing_snapshot, cx);
        diff.set_secondary_diff(trailing_unstaged.clone(), cx);
        diff
    });
    let _trailing_uncommitted_view = open_settings_view(&trailing_uncommitted, cx);
    cx.run_until_parked();
    let trailing_unstaged_snap = trailing_unstaged.read_with(cx, |diff, cx| diff.snapshot(cx));
    let trailing_uncommitted_snap =
        trailing_uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
    let trailing_hunks: Vec<_> = trailing_uncommitted_snap
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks(&trailing_snapshot)
        .collect();
    for order in [&[0usize, 1usize][..], &[1, 0]] {
        let mut snapshot_copy = trailing_uncommitted_snap.clone();
        for &index in order {
            let hunk = &trailing_hunks[index];
            let (_, pending) = ready_views(
                &snapshot_copy,
                &trailing_unstaged_snap,
                WhitespaceDiffFilter::FollowSettings,
            )
            .map(|(uncommitted, unstaged)| {
                IndexEditRequest {
                    uncommitted,
                    unstaged,
                    hunks: std::slice::from_ref(hunk),
                    buffer: &trailing_snapshot,
                    stage: true,
                    file_exists: true,
                }
                .compute()
            })
            .unwrap();
            snapshot_copy = trailing_uncommitted.update(cx, |diff, cx| {
                diff.set_pending_hunks(&pending, &trailing_snapshot, cx);
                diff.snapshot(cx)
            });
        }
        let pending_hunks: Vec<_> = snapshot_copy
            .view(WhitespaceDiffFilter::FollowSettings)
            .hunks(&trailing_snapshot)
            .collect();
        assert_eq!(
            pending_hunks[0].secondary_status,
            DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
        );
        assert_eq!(
            pending_hunks[1].secondary_status,
            DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
        );
    }

    // Unstaging a pure deletion over a hidden blank-line deletion in `unstaged` must keep `\n`.
    let hidden_head = "let a = 1;\n\nlet b = 2;\nc = 3;\n";
    let hidden_index = "let a = 1;\n\nc = 3;\n";
    let hidden_worktree = "let a = 1;\nc = 3;\n";
    let hidden_buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(3).unwrap(),
        hidden_worktree.to_string(),
    );
    let hidden_snapshot = hidden_buffer.snapshot();
    let hidden_unstaged =
        cx.new(|cx| BufferDiff::new_with_base_text(hidden_index, &hidden_snapshot, cx));
    let _hidden_unstaged_view = open_settings_view(&hidden_unstaged, cx);
    cx.run_until_parked();
    let hidden_uncommitted = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(hidden_head, &hidden_snapshot, cx);
        diff.set_secondary_diff(hidden_unstaged.clone(), cx);
        diff
    });
    let _hidden_uncommitted_view = open_settings_view(&hidden_uncommitted, cx);
    cx.run_until_parked();
    let hidden_unstaged_snap = hidden_unstaged.read_with(cx, |diff, cx| diff.snapshot(cx));
    let hidden_uncommitted_snap = hidden_uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
    let hidden_hunks: Vec<_> = hidden_uncommitted_snap
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks(&hidden_snapshot)
        .collect();
    assert_eq!(hidden_hunks.len(), 1);
    let (unstage_hidden_edits, _) = ready_views(
        &hidden_uncommitted_snap,
        &hidden_unstaged_snap,
        WhitespaceDiffFilter::FollowSettings,
    )
    .map(|(uncommitted, unstaged)| {
        IndexEditRequest {
            uncommitted,
            unstaged,
            hunks: &hidden_hunks,
            buffer: &hidden_snapshot,
            stage: false,
            file_exists: true,
        }
        .compute()
    })
    .unwrap();
    assert_eq!(
        apply_index_edits(hidden_index, &unstage_hidden_edits.unwrap()),
        hidden_head
    );

    // `IgnoreWhitespace` must stay monotonic vs `TrimWhitespace` on EOF trailing newline only.
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(r#"{"whitespace_diff_mode": "ignore_whitespace"}"#, cx)
                .unwrap();
        });
    });
    let eof_buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(4).unwrap(),
        "let a = 1;\n".to_string(),
    );
    let eof_snapshot = eof_buffer.snapshot();
    let eof_diff = cx.new(|cx| BufferDiff::new_with_base_text("let a = 1;", &eof_snapshot, cx));
    let _eof_diff_view = open_settings_view(&eof_diff, cx);
    cx.run_until_parked();
    assert_eq!(
        eof_diff.read_with(cx, |diff, cx| diff
            .snapshot(cx)
            .view(WhitespaceDiffFilter::FollowSettings)
            .hunks(&eof_snapshot)
            .count()),
        0
    );
}

#[gpui::test(iterations = 100)]
async fn test_patch_for_range_ignore_whitespace_random(cx: &mut TestAppContext, mut rng: StdRng) {
    use gpui::BorrowAppContext as _;
    use settings::SettingsStore;

    fn gen_line(rng: &mut StdRng) -> String {
        match rng.random_range(0..5) {
            0 => "\n".to_owned(),
            1 => {
                let c = rng.random_range('a'..='z');
                format!("    f({c});\n")
            }
            2 => {
                let c = rng.random_range('a'..='z');
                format!("  f(\n    {c}\n  );\n")
            }
            _ => {
                let c = rng.random_range('A'..='Z');
                format!("{c}{c}{c}();\n")
            }
        }
    }

    fn gen_text(rng: &mut StdRng, line_count: usize) -> String {
        (0..line_count).map(|_| gen_line(rng)).collect()
    }

    fn random_point_in_text(rng: &mut StdRng, lines: &[&str]) -> Point {
        if lines.is_empty() {
            return Point::zero();
        }
        let row = rng.random_range(0..lines.len() as u32);
        let line = lines[row as usize];
        let col = if line.is_empty() {
            0
        } else {
            rng.random_range(0..=line.len() as u32)
        };
        Point::new(row, col)
    }

    fn random_range_in_text(rng: &mut StdRng, lines: &[&str]) -> RangeInclusive<Point> {
        let start = random_point_in_text(rng, lines);
        let end = random_point_in_text(rng, lines);
        if start <= end {
            start..=end
        } else {
            end..=start
        }
    }

    fn points_in_range(range: &RangeInclusive<Point>, lines: &[&str]) -> Vec<Point> {
        let mut points = Vec::new();
        for row in range.start().row..=range.end().row {
            if row as usize >= lines.len() {
                points.push(Point::new(row, 0));
                continue;
            }
            let line = lines[row as usize];
            let start_col = if row == range.start().row {
                range.start().column
            } else {
                0
            };
            let end_col = if row == range.end().row {
                range.end().column
            } else {
                line.len() as u32
            };
            for col in start_col..=end_col {
                points.push(Point::new(row, col));
            }
        }
        points
    }

    cx.update(|cx| {
        let store = SettingsStore::new(cx, &settings::default_settings());
        cx.set_global(store);
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(
                    r#"{"whitespace_diff_mode": "ignore_whitespace_and_empty_lines"}"#,
                    cx,
                )
                .unwrap();
        });
    });

    let rng = &mut rng;
    let base_line_count = rng.random_range(4..14);
    let base_text = gen_text(rng, base_line_count);
    let initial_line_count = rng.random_range(4..14);
    let initial_buffer_text = gen_text(rng, initial_line_count);
    let mut buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        initial_buffer_text.clone(),
    );
    let initial_snapshot = buffer.snapshot();
    let diff_entity =
        cx.new(|cx| BufferDiff::new_with_base_text(&base_text, &initial_snapshot, cx));
    let _diff_view = open_settings_view(&diff_entity, cx);
    cx.run_until_parked();
    let diff = diff_entity.read_with(cx, |diff, cx| diff.snapshot(cx));
    assert!(
        diff.view(WhitespaceDiffFilter::FollowSettings)
            .has_requested_mode()
    );

    for _ in 0..rng.random_range(1..=4) {
        let buffer_text = buffer.text();
        if buffer_text.is_empty() {
            buffer.edit([(0..0, gen_line(rng))]);
        } else {
            let lines: Vec<&str> = buffer_text.lines().collect();
            let start_row = rng.random_range(0..lines.len());
            let end_row = rng.random_range(start_row..=lines.len().min(start_row + 3));
            let start_col = if start_row < lines.len() {
                rng.random_range(0..=lines[start_row].len())
            } else {
                0
            };
            let end_col = if end_row < lines.len() {
                rng.random_range(0..=lines[end_row].len())
            } else {
                0
            };
            let start_offset = buffer
                .point_to_offset(Point::new(start_row as u32, start_col as u32))
                .min(buffer.len());
            let end_offset = buffer
                .point_to_offset(Point::new(end_row as u32, end_col as u32))
                .min(buffer.len());
            let (start, end) = if start_offset <= end_offset {
                (start_offset, end_offset)
            } else {
                (end_offset, start_offset)
            };
            let new_text = if rng.random_bool(0.3) {
                String::new()
            } else {
                let added_line_count = rng.random_range(0..=2);
                gen_text(rng, added_line_count)
            };
            buffer.edit([(start..end, new_text)]);
        }
    }

    let buffer_snapshot = buffer.snapshot();
    let buffer_text = buffer_snapshot.text();
    let buffer_lines: Vec<&str> = buffer_text.lines().collect();
    let base_lines: Vec<&str> = base_text.lines().collect();

    for _ in 0..10 {
        let range = random_range_in_text(rng, &buffer_lines);
        let optimized_patch = diff
            .view(WhitespaceDiffFilter::FollowSettings)
            .patch_for_buffer_range(range.clone(), &buffer_snapshot);
        let naive_patch = diff.patch_for_buffer_range_naive(&buffer_snapshot);
        for point in points_in_range(&range, &buffer_lines) {
            assert_eq!(
                optimized_patch.edit_for_old_position(point),
                naive_patch.edit_for_old_position(point),
                "whitespace patch_for_buffer_range mismatch at {point:?} in {range:?}\nbase={base_text:?}\ninit={initial_buffer_text:?}\ncurr={buffer_text:?}"
            );
        }
    }

    for _ in 0..10 {
        let range = random_range_in_text(rng, &base_lines);
        let optimized_patch = diff
            .view(WhitespaceDiffFilter::FollowSettings)
            .patch_for_base_text_range(range.clone(), &buffer_snapshot);
        let naive_patch = diff.patch_for_base_text_range_naive(&buffer_snapshot);
        for point in points_in_range(&range, &base_lines) {
            let alignment_points: Vec<_> = diff
                .view(WhitespaceDiffFilter::FollowSettings)
                .alignment_hunks()
                .iter()
                .map(|hunk| {
                    (
                        diff.base_text()
                            .offset_to_point(hunk.diff_base_byte_range.start)
                            ..diff
                                .base_text()
                                .offset_to_point(hunk.diff_base_byte_range.end),
                        hunk.buffer_range.to_point(diff.buffer_snapshot()),
                    )
                })
                .collect();
            assert_eq!(
                optimized_patch.edit_for_old_position(point),
                naive_patch.edit_for_old_position(point),
                "whitespace patch_for_base_text_range mismatch at {point:?} in {range:?}\nbase={base_text:?}\ninit={initial_buffer_text:?}\ncurr={buffer_text:?}\nalign={alignment_points:?}\nopt={:?}\nnaive={:?}",
                optimized_patch.edits(),
                naive_patch.edits(),
            );
        }
    }
}

/// A diff view's whitespace control must win over the mode resolved from
/// per-file and per-language settings, in both directions.
#[gpui::test]
async fn test_viewer_override_takes_precedence_over_settings(cx: &mut gpui::TestAppContext) {
    use gpui::BorrowAppContext as _;
    use settings::SettingsStore;

    cx.update(|cx| {
        let store = SettingsStore::new(cx, &settings::default_settings());
        cx.set_global(store);
    });

    let base_text = "    println!(\"hello\");\n";
    let buffer_text = "      println!(\"hello\");  \n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        buffer_text.to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let diff = cx.new(|cx| BufferDiff::new(&buffer_snapshot, None, None, cx));
    let _diff_view = open_settings_view(&diff, cx);
    cx.run_until_parked();
    let viewer = cx.new(|_| ());

    let set_user_mode = |mode: &str, cx: &mut gpui::TestAppContext| {
        let settings = format!(r#"{{"whitespace_diff_mode": "{mode}"}}"#);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.set_user_settings(&settings, cx).unwrap();
            });
        });
    };
    let visible_hunks = |filter: WhitespaceDiffFilter, cx: &mut gpui::TestAppContext| {
        diff.read_with(cx, |diff, cx| {
            diff.snapshot(cx)
                .view(filter)
                .hunks(&buffer_snapshot)
                .count()
        })
    };

    set_user_mode("ignore_whitespace", cx);
    diff.update(cx, |diff, cx| {
        diff.set_base_text(Some(Arc::from(base_text)), buffer_snapshot.clone(), cx)
    })
    .await;
    cx.run_until_parked();

    assert_eq!(visible_hunks(WhitespaceDiffFilter::FollowSettings, cx), 0);
    assert_eq!(
        visible_hunks(WhitespaceDiffFilter::Override(WhitespaceDiffMode::None), cx),
        1,
        "showing all changes must beat a scoped setting that filters whitespace"
    );

    set_user_mode("none", cx);
    diff.update(cx, |diff, cx| {
        diff.recalculate_diff_sync(&buffer_snapshot, cx)
    });
    assert_eq!(visible_hunks(WhitespaceDiffFilter::FollowSettings, cx), 1);
    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    cx.run_until_parked();
    assert_eq!(
        visible_hunks(
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx
        ),
        0,
        "hiding whitespace must beat a scoped setting that shows everything"
    );
    assert_eq!(visible_hunks(WhitespaceDiffFilter::FollowSettings, cx), 1);

    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Disabled,
            cx,
        );
    });
    cx.run_until_parked();
    diff.read_with(cx, |diff, cx| {
        assert!(
            !diff
                .snapshot(cx)
                .has_whitespace_diff_mode(WhitespaceDiffMode::IgnoreWhitespace)
        );
    });
}

/// Until the viewer's mode has been computed, the view falls back to raw hunks;
/// it must settle on the forced mode once the recalculation lands, and a later
/// diff update must keep computing that mode.
#[gpui::test]
async fn test_viewer_override_settles_after_recalculation(cx: &mut gpui::TestAppContext) {
    use settings::SettingsStore;

    cx.update(|cx| {
        let store = SettingsStore::new(cx, &settings::default_settings());
        cx.set_global(store);
    });
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        "      println!(\"hello\");  \n".to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let diff = cx.new(|cx| BufferDiff::new(&buffer_snapshot, None, None, cx));
    diff.update(cx, |diff, cx| {
        diff.set_base_text(
            Some(Arc::from("    println!(\"hello\");\n")),
            buffer_snapshot.clone(),
            cx,
        )
    })
    .await;
    cx.run_until_parked();
    let viewer = cx.new(|_| ());
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    let effective_mode = |cx: &mut gpui::TestAppContext| {
        diff.read_with(cx, |diff, cx| diff.snapshot(cx).view(filter).mode())
    };

    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    assert_eq!(effective_mode(cx), WhitespaceDiffMode::None);
    cx.run_until_parked();
    assert_eq!(effective_mode(cx), WhitespaceDiffMode::IgnoreWhitespace);

    diff.update(cx, |diff, cx| {
        diff.recalculate_diff_sync(&buffer_snapshot, cx)
    });
    assert_eq!(effective_mode(cx), WhitespaceDiffMode::IgnoreWhitespace);
}

fn override_test_settings(cx: &mut gpui::TestAppContext) {
    use settings::SettingsStore;
    cx.update(|cx| {
        let store = SettingsStore::new(cx, &settings::default_settings());
        cx.set_global(store);
    });
}

fn override_test_set_user_mode(mode: &str, cx: &mut gpui::TestAppContext) {
    use gpui::BorrowAppContext as _;
    use settings::SettingsStore;
    let settings = format!(r#"{{"whitespace_diff_mode": "{mode}"}}"#);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.set_user_settings(&settings, cx).unwrap();
        });
    });
}

/// Finishes background work only, leaving foreground continuations queued,
/// then takes the finished task's output without running the scheduler.
fn override_test_finish_in_background<T: 'static>(
    task: gpui::Task<T>,
    cx: &mut gpui::TestAppContext,
) -> T {
    use std::future::Future as _;
    while cx.dispatcher.tick(true) {}
    let mut task = std::pin::pin!(task);
    let waker = std::task::Waker::noop();
    let mut context = std::task::Context::from_waker(waker);
    match task.as_mut().poll(&mut context) {
        std::task::Poll::Ready(value) => value,
        std::task::Poll::Pending => panic!("task still pending after background ticks"),
    }
}

fn override_test_start_recalculation(
    diff: &Entity<BufferDiff>,
    buffer_snapshot: &text::BufferSnapshot,
    cx: &mut gpui::TestAppContext,
) -> gpui::Task<BufferDiffUpdate> {
    diff.read_with(cx, |diff, cx| {
        let base_text = diff.base_text(cx);
        diff.update_diff(
            buffer_snapshot.clone(),
            &base_text,
            Some(Arc::from(base_text.text())),
            cx,
        )
    })
}

/// A recalculation that started before the viewer picked a mode and lands
/// after the override recalculation must not drop the override.
#[gpui::test]
async fn test_in_flight_recalculation_keeps_viewer_override(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        "      println!(\"hello\");  \n".to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let diff = cx.new(|cx| {
        BufferDiff::new_with_base_text("    println!(\"hello\");\n", &buffer_snapshot, cx)
    });
    cx.run_until_parked();
    let viewer = cx.new(|_| ());
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    let effective_mode = |cx: &mut gpui::TestAppContext| {
        diff.read_with(cx, |diff, cx| diff.snapshot(cx).view(filter).mode())
    };

    // Like git_store after an edit, save or index change.
    let in_flight = override_test_start_recalculation(&diff, &buffer_snapshot, cx);
    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    cx.run_until_parked();
    assert_eq!(
        effective_mode(cx),
        WhitespaceDiffMode::IgnoreWhitespace,
        "override settled"
    );

    let update = in_flight.await;
    diff.update(cx, |diff, cx| diff.set_snapshot(update, cx));
    cx.run_until_parked();
    let after_in_flight = effective_mode(cx);

    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    cx.run_until_parked();
    let after_repick = effective_mode(cx);
    assert_eq!(
        after_in_flight,
        WhitespaceDiffMode::IgnoreWhitespace,
        "in-flight recalculation dropped the viewer override"
    );
    assert_eq!(after_repick, WhitespaceDiffMode::IgnoreWhitespace);
}

/// When an edit-triggered recalculation started before the pick lands first
/// with a newer buffer, the outdated override update is discarded and the
/// override is recalculated against the newer buffer.
#[gpui::test]
async fn test_override_retried_after_newer_update(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let mut buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        "      println!(\"hello\");  \n".to_string(),
    );
    let diff = cx.new(|cx| {
        BufferDiff::new_with_base_text("    println!(\"hello\");\n", &buffer.snapshot(), cx)
    });
    cx.run_until_parked();
    let viewer = cx.new(|_| ());
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    let effective_mode = |cx: &mut gpui::TestAppContext| {
        diff.read_with(cx, |diff, cx| diff.snapshot(cx).view(filter).mode())
    };

    buffer.edit([(0..0, "// note\n")]);
    let edited = buffer.snapshot();
    let in_flight = override_test_start_recalculation(&diff, &edited, cx);
    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    let update = override_test_finish_in_background(in_flight, cx);
    diff.update(cx, |diff, cx| diff.set_snapshot(update, cx));
    cx.run_until_parked();
    let mode = effective_mode(cx);
    assert_eq!(
        mode,
        WhitespaceDiffMode::IgnoreWhitespace,
        "override recalculation was discarded and nothing retried it"
    );
}

/// An override update that finishes after a settings-driven recalculation
/// must not revert the settings mode that recalculation applied.
#[gpui::test]
async fn test_override_update_keeps_settings_recalculation(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    override_test_set_user_mode("none", cx);
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        "      println!(\"hello\");  \n".to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let diff = cx.new(|cx| {
        BufferDiff::new_with_base_text("    println!(\"hello\");\n", &buffer_snapshot, cx)
    });
    cx.run_until_parked();
    let viewer = cx.new(|_| ());

    // The diff view's control picks ignore-whitespace, then saves it as the
    // user default, which reloads settings.
    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    override_test_set_user_mode("ignore_whitespace", cx);
    // Like git_store's recalculate_diffs_on_settings_change.
    let settings_recalculation = override_test_start_recalculation(&diff, &buffer_snapshot, cx);
    let update = override_test_finish_in_background(settings_recalculation, cx);
    diff.update(cx, |diff, cx| diff.set_snapshot(update, cx));
    let settings_mode_before =
        diff.read_with(cx, |diff, cx| diff.snapshot(cx).whitespace_diff_mode());
    cx.run_until_parked();
    let settings_mode_after =
        diff.read_with(cx, |diff, cx| diff.snapshot(cx).whitespace_diff_mode());
    assert_eq!(settings_mode_before, WhitespaceDiffMode::IgnoreWhitespace);
    assert_eq!(
        settings_mode_after,
        WhitespaceDiffMode::IgnoreWhitespace,
        "stale override update reverted the settings-driven mode"
    );
}

/// A reader that refreshes only on the uncommitted diff's events, as MultiBuffer does, must see the
/// settled secondary status whichever order the two diffs finish their override recalculation in.
#[gpui::test(iterations = 40)]
async fn test_primary_listener_sees_settled_secondary_status(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let head_text = "foo(1);\nbar();\n";
    let index_text = "foo(2);\nbar();\n";
    let buffer_text = "foo(2);  \nbar();\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        buffer_text.to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let unstaged_diff =
        cx.new(|cx| BufferDiff::new_with_base_text(index_text, &buffer_snapshot, cx));
    let uncommitted_diff = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head_text, &buffer_snapshot, cx);
        diff.set_secondary_diff(unstaged_diff.clone(), cx);
        diff
    });
    cx.run_until_parked();
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    let statuses = {
        let buffer_snapshot = buffer_snapshot.clone();
        move |snapshot: &BufferDiffSnapshot| {
            snapshot
                .view(filter)
                .hunks(&buffer_snapshot)
                .map(|hunk| hunk.secondary_status)
                .collect::<Vec<_>>()
        }
    };

    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let seen = seen.clone();
        let statuses = statuses.clone();
        cx.subscribe(&uncommitted_diff, move |diff, event, cx| {
            if let BufferDiffEvent::DiffChanged(_) = event {
                seen.borrow_mut()
                    .push(statuses(&diff.read(cx).snapshot(cx)));
            }
        })
    });
    let viewer = cx.new(|_| ());
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    cx.run_until_parked();

    let actual = uncommitted_diff.read_with(cx, |diff, cx| statuses(&diff.snapshot(cx)));
    let last_seen = seen.borrow().last().cloned();
    assert_eq!(
        last_seen.as_ref(),
        Some(&actual),
        "listener of the uncommitted diff kept a stale secondary status"
    );
}

/// Unstaging from a whitespace-filtered uncommitted view computes index edits from the uncommitted
/// diff and its unstaged secondary. While either lacks the view's mode, or the two hold different
/// modes, it must refuse instead of following raw hunks or reporting success with no edits.
#[gpui::test]
async fn test_uncommitted_index_edits_refuse_until_both_diffs_hold_the_mode(
    cx: &mut gpui::TestAppContext,
) {
    override_test_settings(cx);
    let head = "foo(1);\nbar();\n";
    let staged = "  foo(1);\nBAR();\n";
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        staged.to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let unstaged_diff = cx.new(|cx| BufferDiff::new_with_base_text(staged, &buffer_snapshot, cx));
    let uncommitted_diff = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head, &buffer_snapshot, cx);
        diff.set_secondary_diff(unstaged_diff.clone(), cx);
        diff
    });
    cx.run_until_parked();
    let raw = uncommitted_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let raw_unstaged = unstaged_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let unstage = |uncommitted: &BufferDiffSnapshot, unstaged: &BufferDiffSnapshot| {
        let hunks = uncommitted
            .view(filter)
            .hunks(&buffer_snapshot)
            .collect::<Vec<_>>();
        ready_views(&uncommitted, unstaged, filter)
            .map(|(uncommitted, unstaged)| {
                IndexEditRequest {
                    uncommitted,
                    unstaged,
                    hunks: &hunks,
                    buffer: &buffer_snapshot,
                    stage: false,
                    file_exists: true,
                }
                .compute()
            })
            .map(|(edits, _)| edits)
    };
    assert_eq!(unstage(&raw, &raw_unstaged), Err(WhitespaceModePending));
    assert!(!raw.view(filter).is_ready());

    let viewer = cx.new(|_| ());
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    cx.run_until_parked();
    let settled = uncommitted_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let settled_unstaged = unstaged_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    assert_eq!(unstage(&settled, &raw_unstaged), Err(WhitespaceModePending));
    assert!(settled.view(filter).is_ready());

    let edits = unstage(&settled, &settled_unstaged)
        .expect("both diffs hold the mode")
        .expect("`None` edits would remove the file from the index");
    let mut index = Rope::from(staged);
    for (range, text) in edits.iter().rev() {
        index.replace(range.clone(), text);
    }
    assert_eq!(index.to_string(), "  foo(1);\nbar();\n");
}

/// Staging under the view's whitespace control while the unstaged diff
/// has not yet computed the viewer's mode must either match the settled result
/// or leave the index alone, never write hidden whitespace.
#[gpui::test]
async fn test_stage_during_override_window_never_writes_hidden_whitespace(
    cx: &mut gpui::TestAppContext,
) {
    override_test_settings(cx);
    let cases = [
        ("a(1);\n", "a(1);\n", "  a(2);  \n"),
        (
            "foo(1);\nbar();\n",
            "foo(2);\nbar();\n",
            "foo(2);  \nbar();\n",
        ),
    ];
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    let mut mismatches = Vec::new();
    for (head_text, index_text, buffer_text) in cases {
        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            buffer_text.to_string(),
        );
        let buffer_snapshot = buffer.snapshot();
        let unstaged_diff =
            cx.new(|cx| BufferDiff::new_with_base_text(index_text, &buffer_snapshot, cx));
        let uncommitted_diff = cx.new(|cx| {
            let mut diff = BufferDiff::new_with_base_text(head_text, &buffer_snapshot, cx);
            diff.set_secondary_diff(unstaged_diff.clone(), cx);
            diff
        });
        cx.run_until_parked();
        let unstaged_raw = unstaged_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
        let viewer = cx.new(|_| ());
        uncommitted_diff.update(cx, |diff, cx| {
            diff.set_viewer_whitespace_filter(
                viewer.downgrade().into(),
                WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
                cx,
            );
        });
        cx.run_until_parked();
        let steady = uncommitted_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
        let unstaged_steady = unstaged_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
        let mut window = steady.clone();
        window.secondary_diff = Some(Arc::new(unstaged_raw.clone()));

        let apply = |snapshot: &BufferDiffSnapshot, unstaged: &BufferDiffSnapshot, stage: bool| {
            let hunks = snapshot
                .view(filter)
                .hunks(&buffer_snapshot)
                .collect::<Vec<_>>();
            let statuses = hunks
                .iter()
                .map(|hunk| hunk.secondary_status)
                .collect::<Vec<_>>();
            let Ok((edits, _)) =
                ready_views(&snapshot, unstaged, filter).map(|(uncommitted, unstaged)| {
                    IndexEditRequest {
                        uncommitted,
                        unstaged,
                        hunks: &hunks,
                        buffer: &buffer_snapshot,
                        stage,
                        file_exists: true,
                    }
                    .compute()
                })
            else {
                return (statuses, unstaged.base_text.text());
            };
            let edits = edits.expect("`None` edits would remove the file from the index");
            let mut index = unstaged.base_text.as_rope().clone();
            for (range, text) in edits.iter().rev() {
                index.replace(range.clone(), text);
            }
            (statuses, index.to_string())
        };
        for stage in [true, false] {
            let steady_result = apply(&steady, &unstaged_steady, stage);
            let window_result = apply(&window, &unstaged_raw, stage);
            let window_unchanged = window_result.1 == unstaged_raw.base_text.text();
            if steady_result.1 != window_result.1 && !window_unchanged {
                mismatches.push((head_text, stage));
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "index result depends on secondary timing: {mismatches:?}"
    );
}

/// Git_store computes the unstaged update, then the uncommitted update, then
/// applies both. A pick between the two leaves the unstaged diff without the
/// mode until the override recalculation lands; the diffs must then settle in
/// the same mode and staging must not write whitespace the view hides.
#[gpui::test]
async fn test_git_store_update_order_settles_mixed_modes(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let head_text = "foo(1);\nbar();\n";
    let index_text = "foo(2);\nbar();\n";
    let buffer_text = "foo(2);  \nbar();\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        buffer_text.to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let unstaged_diff =
        cx.new(|cx| BufferDiff::new_with_base_text(index_text, &buffer_snapshot, cx));
    let uncommitted_diff = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head_text, &buffer_snapshot, cx);
        diff.set_secondary_diff(unstaged_diff.clone(), cx);
        diff
    });
    cx.run_until_parked();
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    let viewer = cx.new(|_| ());

    let unstaged_task = override_test_start_recalculation(&unstaged_diff, &buffer_snapshot, cx);
    let unstaged_update = override_test_finish_in_background(unstaged_task, cx);
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    let uncommitted_task =
        override_test_start_recalculation(&uncommitted_diff, &buffer_snapshot, cx);
    let uncommitted_update = override_test_finish_in_background(uncommitted_task, cx);
    cx.run_until_parked();
    let unstaged_range = unstaged_diff.update(cx, |diff, cx| {
        diff.set_snapshot_with_secondary(unstaged_update, None, true, cx)
    });
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_snapshot_with_secondary(uncommitted_update, unstaged_range, true, cx)
    });
    cx.run_until_parked();

    let primary = uncommitted_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let unstaged = unstaged_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let hunks = primary
        .view(filter)
        .hunks(&buffer_snapshot)
        .collect::<Vec<_>>();
    let (edits, _) = ready_views(&primary, &unstaged, filter)
        .map(|(uncommitted, unstaged)| {
            IndexEditRequest {
                uncommitted,
                unstaged,
                hunks: &hunks,
                buffer: &buffer_snapshot,
                stage: true,
                file_exists: true,
            }
            .compute()
        })
        .unwrap();
    let edits = edits.expect("`None` edits would remove the file from the index");
    let mut index = unstaged.base_text.as_rope().clone();
    for (range, text) in edits.iter().rev() {
        index.replace(range.clone(), text);
    }
    assert_eq!(
        index.to_string(),
        unstaged.base_text.text(),
        "staging a hunk whose only difference is hidden whitespace must not change the index"
    );
    assert_eq!(
        unstaged.view(filter).mode(),
        WhitespaceDiffMode::IgnoreWhitespace,
        "unstaged diff lost the viewer mode while the uncommitted diff kept it"
    );
}

fn diff_with_language(
    base_text: &str,
    language: Option<Arc<language::Language>>,
    settings_language: Option<Arc<language::Language>>,
    buffer_snapshot: &text::BufferSnapshot,
    cx: &mut gpui::TestAppContext,
) -> Entity<BufferDiff> {
    let base_text_buffer = cx.new(|cx| {
        let mut buffer = language::Buffer::local(base_text.to_string(), cx);
        buffer.set_language(language, cx);
        buffer.set_capability(language::Capability::ReadOnly, cx);
        buffer
    });
    cx.run_until_parked();
    let diff = cx.new(|cx| {
        let mut diff =
            BufferDiff::new_with_base_text_buffer(buffer_snapshot, base_text_buffer.clone(), cx);
        diff.set_settings_language(settings_language);
        diff
    });
    let base = base_text_buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let update = diff.read_with(cx, |diff, cx| {
        diff.update_diff(
            buffer_snapshot.clone(),
            &base,
            Some(Arc::from(base.text())),
            cx,
        )
    });
    let update = cx.foreground_executor().block_on(update);
    diff.update(cx, |diff, cx| {
        diff.set_snapshot(update, cx);
    });
    cx.run_until_parked();
    diff
}

fn unstage_all_hunks(
    primary: &BufferDiffSnapshot,
    unstaged: &BufferDiffSnapshot,
    buffer_snapshot: &text::BufferSnapshot,
    filter: WhitespaceDiffFilter,
) -> Result<(Vec<DiffHunkSecondaryStatus>, Option<String>), WhitespaceModePending> {
    let hunks = primary
        .view(filter)
        .hunks(buffer_snapshot)
        .collect::<Vec<_>>();
    let statuses = hunks.iter().map(|hunk| hunk.secondary_status).collect();
    let (edits, _) = ready_views(&primary, unstaged, filter).map(|(uncommitted, unstaged)| {
        IndexEditRequest {
            uncommitted,
            unstaged,
            hunks: &hunks,
            buffer: buffer_snapshot,
            stage: false,
            file_exists: true,
        }
        .compute()
    })?;
    // git_store maps `None` to "no index entry" and runs `git update-index --force-remove` for it.
    let index = edits.map(|edits| {
        let mut index = unstaged.base_text.as_rope().clone();
        for (range, text) in edits.iter().rev() {
            index.replace(range.clone(), text);
        }
        index.to_string()
    });
    Ok((statuses, index))
}

/// With a per-language whitespace setting, the unstaged diff resolves the settings through the
/// file's language, as the uncommitted diff does, even though its index text has no language.
/// Unstaging a staged hunk then restores HEAD's text instead of returning `None`, which git_store
/// writes as removing the file from the index.
#[gpui::test]
async fn test_unstage_with_language_scoped_setting_restores_head_text(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::BorrowAppContext as _;
    use settings::SettingsStore;
    override_test_settings(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(
                    r#"{"languages": {"Rust": {"whitespace_diff_mode": "ignore_whitespace"}}}"#,
                    cx,
                )
                .unwrap();
        });
    });
    let rust = Arc::new(language::Language::new(
        language::LanguageConfig {
            name: "Rust".into(),
            ..Default::default()
        },
        None,
    ));
    let head_text = "a(1);\nb();\n";
    let index_text = "a(2);\nb();\n";
    let buffer_text = "a(2);\nb();\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        buffer_text.to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let unstaged_diff =
        diff_with_language(index_text, None, Some(rust.clone()), &buffer_snapshot, cx);
    let uncommitted_diff = diff_with_language(head_text, Some(rust), None, &buffer_snapshot, cx);
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_secondary_diff(unstaged_diff.clone(), cx)
    });
    let _view = open_settings_view(&uncommitted_diff, cx);
    cx.run_until_parked();

    let primary = uncommitted_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let unstaged = unstaged_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let filter = WhitespaceDiffFilter::FollowSettings;
    let (_, index) = unstage_all_hunks(&primary, &unstaged, &buffer_snapshot, filter).unwrap();
    assert_eq!(
        index.as_deref(),
        Some(head_text),
        "unstaging a staged hunk must restore HEAD's line in the index"
    );
}

/// While the uncommitted diff has the viewer mode and the unstaged diff does
/// not yet, unstaging must refuse. It once returned `None` edits there, which
/// git_store writes as removing the file from the index.
#[gpui::test]
async fn test_unstage_in_override_window_never_removes_index_entry(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let head_text = "foo(1);\nbar();\n";
    let index_text = "foo(2);\nbar();\n";
    let buffer_text = "foo(2);\nbar();\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        buffer_text.to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let unstaged_diff =
        cx.new(|cx| BufferDiff::new_with_base_text(index_text, &buffer_snapshot, cx));
    let uncommitted_diff = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head_text, &buffer_snapshot, cx);
        diff.set_secondary_diff(unstaged_diff.clone(), cx);
        diff
    });
    cx.run_until_parked();
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    let viewer = cx.new(|_| ());

    let unstaged_task = override_test_start_recalculation(&unstaged_diff, &buffer_snapshot, cx);
    let unstaged_update = override_test_finish_in_background(unstaged_task, cx);
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    let uncommitted_task =
        override_test_start_recalculation(&uncommitted_diff, &buffer_snapshot, cx);
    let uncommitted_update = override_test_finish_in_background(uncommitted_task, cx);
    let unstaged_range = unstaged_diff.update(cx, |diff, cx| {
        diff.set_snapshot_with_secondary(unstaged_update, None, true, cx)
    });
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_snapshot_with_secondary(uncommitted_update, unstaged_range, true, cx)
    });

    // Inside the window: the reconcile task has not landed yet.
    let primary = uncommitted_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let unstaged = unstaged_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let window = unstage_all_hunks(&primary, &unstaged, &buffer_snapshot, filter);
    cx.run_until_parked();
    let primary = uncommitted_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let unstaged = unstaged_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let settled = unstage_all_hunks(&primary, &unstaged, &buffer_snapshot, filter).unwrap();
    assert_eq!(settled.1.as_deref(), Some(head_text));
    assert_eq!(
        window,
        Err(WhitespaceModePending),
        "unstage in the mixed-mode window must refuse; `None` edits would remove the file from the index"
    );
}

/// The production stage path reads the unstaged diff's own hunks for the view's filter, so it must
/// be able to tell that the unstaged diff has not computed the view's mode yet.
#[gpui::test]
async fn test_unstaged_diff_not_ready_until_override_lands(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let head_text = "foo(1);\nbar();\n";
    let index_text = "foo(2);\nbar();\n";
    let buffer_text = "foo(2);  \nbar();\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        buffer_text.to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let unstaged_diff =
        cx.new(|cx| BufferDiff::new_with_base_text(index_text, &buffer_snapshot, cx));
    let uncommitted_diff = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head_text, &buffer_snapshot, cx);
        diff.set_secondary_diff(unstaged_diff.clone(), cx);
        diff
    });
    cx.run_until_parked();
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    let viewer = cx.new(|_| ());

    let unstaged_task = override_test_start_recalculation(&unstaged_diff, &buffer_snapshot, cx);
    let unstaged_update = override_test_finish_in_background(unstaged_task, cx);
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    let uncommitted_task =
        override_test_start_recalculation(&uncommitted_diff, &buffer_snapshot, cx);
    let uncommitted_update = override_test_finish_in_background(uncommitted_task, cx);
    let unstaged_range = unstaged_diff.update(cx, |diff, cx| {
        diff.set_snapshot_with_secondary(unstaged_update, None, true, cx)
    });
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_snapshot_with_secondary(uncommitted_update, unstaged_range, true, cx)
    });

    let unstaged_ready = |cx: &mut gpui::TestAppContext| {
        unstaged_diff.read_with(cx, |diff, cx| {
            diff.snapshot(cx).view(filter).has_requested_mode()
        })
    };
    assert!(
        !unstaged_ready(cx),
        "staging from the unstaged diff before it holds the view's mode would stage hidden whitespace"
    );
    cx.run_until_parked();
    assert!(unstaged_ready(cx));
}

/// Reconciling must settle even when the secondary diff has no snapshot yet.
#[gpui::test]
async fn test_reconcile_settles_when_secondary_has_no_snapshot(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        "  a();  \n".to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let unstaged_diff = cx.new(|cx| BufferDiff::new(&buffer_snapshot, None, None, cx));
    let uncommitted_diff = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text("a();\n", &buffer_snapshot, cx);
        diff.set_secondary_diff(unstaged_diff.clone(), cx);
        diff
    });
    cx.run_until_parked();
    let viewer = cx.new(|_| ());
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    let mut ticks = 0usize;
    while cx.dispatcher.tick(false) {
        ticks += 1;
        if ticks > 100_000 {
            break;
        }
    }
    let effective = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .view(WhitespaceDiffFilter::Override(
                WhitespaceDiffMode::IgnoreWhitespace,
            ))
            .mode()
    });
    assert!(
        ticks < 100_000,
        "reconcile never settles while the secondary has no snapshot"
    );
    assert_eq!(effective, WhitespaceDiffMode::IgnoreWhitespace);
}

/// A language-only change (same whitespace mode and word diff) must still make an in-flight
/// override update outdated, so it cannot land over the newer snapshot.
#[gpui::test]
async fn test_language_change_makes_override_update_outdated(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let old_language = Arc::new(language::Language::new(
        language::LanguageConfig {
            name: "OldLang".into(),
            ..Default::default()
        },
        None,
    ));
    let new_language = Arc::new(language::Language::new(
        language::LanguageConfig {
            name: "NewLang".into(),
            ..Default::default()
        },
        None,
    ));
    let base_text = "    println!(\"hello\");\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        "      println!(\"hello\");  \n".to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let diff = diff_with_language(base_text, Some(old_language), None, &buffer_snapshot, cx);
    let viewer = cx.new(|_| ());
    // The pick starts the override recalculation with the old language.
    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    // The buffer's language changes; git_store sets it on the base text buffer
    // and recalculates with the override already requested.
    let base_text_buffer = diff.read_with(cx, |diff, _| diff.base_text_buffer().clone());
    base_text_buffer.update(cx, |buffer, cx| buffer.set_language(Some(new_language), cx));
    let recalculation = override_test_start_recalculation(&diff, &buffer_snapshot, cx);
    let update = override_test_finish_in_background(recalculation, cx);
    diff.update(cx, |diff, cx| diff.set_snapshot(update, cx));
    cx.run_until_parked();
    let language_after_override = diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .base_text()
            .language()
            .map(|language| language.name().to_string())
    });
    let live_language = base_text_buffer.read_with(cx, |buffer, _| {
        buffer
            .language()
            .map(|language| language.name().to_string())
    });
    assert_eq!(
        language_after_override, live_language,
        "the in-flight override update replaced the newer snapshot's base text language"
    );
}

/// Word diffs split tokens with a language's completion query characters.
fn language_with_completion_query_characters(
    name: &'static str,
    completion_query_characters: &[char],
) -> Arc<language::Language> {
    Arc::new(language::Language::new(
        language::LanguageConfig {
            name: name.into(),
            completion_query_characters: completion_query_characters.iter().copied().collect(),
            ..Default::default()
        },
        None,
    ))
}

fn buffer_word_diff_texts(
    diff: &Entity<BufferDiff>,
    buffer_snapshot: &text::BufferSnapshot,
    cx: &mut gpui::TestAppContext,
) -> Vec<String> {
    diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .hunks(buffer_snapshot)
            .flat_map(|hunk| hunk.buffer_word_diffs)
            .map(|range| buffer_snapshot.text_for_range(range).collect())
            .collect()
    })
}

/// An index text has no language, so the unstaged diff tokenizes word diffs with the file's
/// language. A change of only that language must recompute the word diffs instead of reusing the
/// previous language's, also when the new language has the previous one's name, as when an
/// extension reloads a language with other word characters.
#[gpui::test]
async fn test_settings_language_change_recomputes_word_diffs(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    for previous_language_name in ["Plain Text", "CSS"] {
        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            "color: dark-blue;\n".to_string(),
        );
        let buffer_snapshot = buffer.snapshot();
        let diff = diff_with_language(
            "color: dark-red;\n",
            None,
            Some(language_with_completion_query_characters(
                previous_language_name,
                &[],
            )),
            &buffer_snapshot,
            cx,
        );
        assert_eq!(
            buffer_word_diff_texts(&diff, &buffer_snapshot, cx),
            ["blue"]
        );

        diff.update(cx, |diff, _| {
            diff.set_settings_language(Some(language_with_completion_query_characters(
                "CSS",
                &['-', '@'],
            )));
        });
        let recalculation = override_test_start_recalculation(&diff, &buffer_snapshot, cx);
        let update = override_test_finish_in_background(recalculation, cx);
        diff.update(cx, |diff, cx| diff.set_snapshot(update, cx));
        cx.run_until_parked();

        assert_eq!(
            buffer_word_diff_texts(&diff, &buffer_snapshot, cx),
            ["dark-blue"],
            "word diffs kept the tokens of the previous language, {previous_language_name}"
        );
    }
}

/// A change of only the settings language must make an in-flight override update outdated, as a
/// base text language change does, so the update cannot land word diffs tokenized with the previous
/// language. This holds also when the new language has the previous one's name.
#[gpui::test]
async fn test_settings_language_change_makes_override_update_outdated(
    cx: &mut gpui::TestAppContext,
) {
    override_test_settings(cx);
    for previous_language_name in ["Plain Text", "CSS"] {
        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            "color: dark-blue;\n".to_string(),
        );
        let buffer_snapshot = buffer.snapshot();
        let diff = diff_with_language(
            "color: dark-red;\n",
            None,
            Some(language_with_completion_query_characters(
                previous_language_name,
                &[],
            )),
            &buffer_snapshot,
            cx,
        );
        let viewer = cx.new(|_| ());
        // The pick starts the override recalculation with the old language.
        diff.update(cx, |diff, cx| {
            diff.set_viewer_whitespace_filter(
                viewer.downgrade().into(),
                WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
                cx,
            );
        });
        // The file's language changes; git_store sets it as the settings
        // language and recalculates with the override already requested.
        diff.update(cx, |diff, _| {
            diff.set_settings_language(Some(language_with_completion_query_characters(
                "CSS",
                &['-', '@'],
            )));
        });
        let recalculation = override_test_start_recalculation(&diff, &buffer_snapshot, cx);
        let update = override_test_finish_in_background(recalculation, cx);
        diff.update(cx, |diff, cx| diff.set_snapshot(update, cx));
        cx.run_until_parked();

        assert_eq!(
            buffer_word_diff_texts(&diff, &buffer_snapshot, cx),
            ["dark-blue"],
            "the in-flight override update replaced the word diffs of the newer \
             language, after {previous_language_name}"
        );
    }
}

/// After the override lands, the uncommitted diff must report the hunk whose secondary status
/// changed, because MultiBuffer caches that status in its transforms and resyncs only the reported
/// range. It reports it once, and the pick itself reports no hunk change: listeners such as the
/// project diff rebuild excerpts on every event.
#[gpui::test]
async fn test_override_landing_reports_secondary_status_change_once(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let head_text = "foo(1);\nbar();\n";
    let index_text = "foo(2);\nbar();\n";
    let buffer_text = "foo(2);  \nbar();\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        buffer_text.to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let unstaged_diff =
        cx.new(|cx| BufferDiff::new_with_base_text(index_text, &buffer_snapshot, cx));
    let uncommitted_diff = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head_text, &buffer_snapshot, cx);
        diff.set_secondary_diff(unstaged_diff.clone(), cx);
        diff
    });
    cx.run_until_parked();
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let events = events.clone();
        cx.subscribe(&uncommitted_diff, move |_, event, _| {
            if let BufferDiffEvent::DiffChanged(changed) = event {
                events.borrow_mut().push(changed.changed_range.clone());
            }
        })
    });
    let viewer = cx.new(|_| ());
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    cx.run_until_parked();
    let landing_rows = events
        .borrow()
        .iter()
        .flatten()
        .map(|range| {
            range.start.to_point(&buffer_snapshot).row..range.end.to_point(&buffer_snapshot).row
        })
        .collect::<Vec<_>>();
    assert_eq!(
        landing_rows.len(),
        1,
        "the landing reported changes in {landing_rows:?}; expected one event"
    );
    assert_eq!(
        landing_rows[0].start, 0,
        "the landing event does not cover the hunk whose secondary status changed"
    );
}

/// When only the secondary diff changes, a regular editor's uncommitted diff reports nothing, as on
/// main, where the two diffs always update together. A diff a filtered view watches reports the
/// change, because there the secondary diff can settle alone.
#[gpui::test]
async fn test_secondary_only_change_is_reported_only_to_filtered_views(
    cx: &mut gpui::TestAppContext,
) {
    override_test_settings(cx);
    let head_text = "foo(1);\nbar();\n";
    let staged_text = "foo(2);\nbar();\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        staged_text.to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let unstaged_diff =
        cx.new(|cx| BufferDiff::new_with_base_text(head_text, &buffer_snapshot, cx));
    let uncommitted_diff = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head_text, &buffer_snapshot, cx);
        diff.set_secondary_diff(unstaged_diff.clone(), cx);
        diff
    });
    cx.run_until_parked();
    let reported_changes = std::rc::Rc::new(std::cell::Cell::new(0));
    let _subscription = cx.update(|cx| {
        let reported_changes = reported_changes.clone();
        cx.subscribe(&uncommitted_diff, move |_, event, _| {
            if let BufferDiffEvent::DiffChanged(_) = event {
                reported_changes.set(reported_changes.get() + 1);
            }
        })
    });

    unstaged_diff
        .update(cx, |diff, cx| {
            diff.set_base_text(Some(staged_text.into()), buffer_snapshot.clone(), cx)
        })
        .await;
    cx.run_until_parked();
    assert_eq!(
        reported_changes.get(),
        0,
        "a regular editor's diff reported a change only its secondary diff made"
    );

    let viewer = cx.new(|_| ());
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    cx.run_until_parked();
    reported_changes.set(0);
    unstaged_diff
        .update(cx, |diff, cx| {
            diff.set_base_text(Some(head_text.into()), buffer_snapshot.clone(), cx)
        })
        .await;
    cx.run_until_parked();
    assert_eq!(
        reported_changes.get(),
        1,
        "a filtered view's diff must report the change its secondary diff made"
    );
}

/// An override update outdated by an edit must not replace the newer snapshot.
#[gpui::test]
async fn test_outdated_override_update_is_not_applied(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let mut buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        "      println!(\"hello\");  \n".to_string(),
    );
    let diff = cx.new(|cx| {
        BufferDiff::new_with_base_text("    println!(\"hello\");\n", &buffer.snapshot(), cx)
    });
    cx.run_until_parked();
    let viewer = cx.new(|_| ());
    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    // Let the override update finish computing but not apply.
    while cx.dispatcher.tick(true) {}
    buffer.edit([(0..0, "// note\n")]);
    let edited = buffer.snapshot();
    // The edit's recalculation starts after the pick, so it already carries the
    // override mode and leaves the in-flight override task in place.
    let recalculation = override_test_start_recalculation(&diff, &edited, cx);
    let update = override_test_finish_in_background(recalculation, cx);
    diff.update(cx, |diff, cx| diff.set_snapshot(update, cx));
    cx.run_until_parked();
    let (version_ok, mode) = diff.read_with(cx, |diff, cx| {
        let snapshot = diff.snapshot(cx);
        (
            snapshot.buffer_snapshot().version() == edited.version(),
            snapshot
                .view(WhitespaceDiffFilter::Override(
                    WhitespaceDiffMode::IgnoreWhitespace,
                ))
                .mode(),
        )
    });
    assert!(
        version_ok,
        "an outdated override update replaced the newer snapshot"
    );
    assert_eq!(mode, WhitespaceDiffMode::IgnoreWhitespace);
}

/// A secondary diff that lands a new base text language while an override
/// update is in flight makes that update outdated. The reconcile must start
/// another update, or the uncommitted diff never gets the requested mode.
#[gpui::test]
async fn test_override_update_outdated_by_secondary_is_retried(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let language = |name: &'static str| {
        Arc::new(language::Language::new(
            language::LanguageConfig {
                name: name.into(),
                ..Default::default()
            },
            None,
        ))
    };
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        "      println!(\"hello\");  \n".to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let base_text = "    println!(\"hello\");\n";
    let unstaged_diff = diff_with_language(
        base_text,
        Some(language("OldLang")),
        None,
        &buffer_snapshot,
        cx,
    );
    let uncommitted_diff = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(base_text, &buffer_snapshot, cx);
        diff.set_secondary_diff(unstaged_diff.clone(), cx);
        diff
    });
    cx.run_until_parked();
    let viewer = cx.new(|_| ());
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    // Let the override update finish computing but not apply.
    while cx.dispatcher.tick(true) {}
    let base_text_buffer = unstaged_diff.read_with(cx, |diff, _| diff.base_text_buffer().clone());
    base_text_buffer.update(cx, |buffer, cx| {
        buffer.set_language(Some(language("NewLang")), cx)
    });
    let recalculation = override_test_start_recalculation(&unstaged_diff, &buffer_snapshot, cx);
    let update = override_test_finish_in_background(recalculation, cx);
    unstaged_diff.update(cx, |diff, cx| diff.set_snapshot(update, cx));
    cx.run_until_parked();
    let mode = uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .view(WhitespaceDiffFilter::Override(
                WhitespaceDiffMode::IgnoreWhitespace,
            ))
            .mode()
    });
    assert_eq!(
        mode,
        WhitespaceDiffMode::IgnoreWhitespace,
        "the outdated override update was dropped without a retry"
    );
}

/// Models MultiBuffer: a hunk's cached secondary status refreshes only when a
/// DiffChanged event of the uncommitted diff covers it.
fn track_cached_status(
    uncommitted_diff: &Entity<BufferDiff>,
    buffer_snapshot: &text::BufferSnapshot,
    filter: WhitespaceDiffFilter,
    cx: &mut gpui::TestAppContext,
) -> (
    std::rc::Rc<std::cell::RefCell<Option<DiffHunkSecondaryStatus>>>,
    gpui::Subscription,
) {
    let cached = std::rc::Rc::new(std::cell::RefCell::new(None));
    let subscription = cx.update(|cx| {
        let cached = cached.clone();
        let buffer_snapshot = buffer_snapshot.clone();
        cx.subscribe(uncommitted_diff, move |diff, event, cx| {
            if let BufferDiffEvent::DiffChanged(changed) = event {
                let covers_row_0 = changed
                    .changed_range
                    .as_ref()
                    .is_some_and(|range| range.start.to_point(&buffer_snapshot).row == 0);
                if covers_row_0 {
                    *cached.borrow_mut() = diff
                        .read(cx)
                        .snapshot(cx)
                        .view(filter)
                        .hunks(&buffer_snapshot)
                        .next()
                        .map(|hunk| hunk.secondary_status);
                }
            }
        })
    });
    (cached, subscription)
}

fn live_status(
    uncommitted_diff: &Entity<BufferDiff>,
    buffer_snapshot: &text::BufferSnapshot,
    filter: WhitespaceDiffFilter,
    cx: &mut gpui::TestAppContext,
) -> Option<DiffHunkSecondaryStatus> {
    uncommitted_diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .view(filter)
            .hunks(buffer_snapshot)
            .next()
            .map(|hunk| hunk.secondary_status)
    })
}

/// git_store's window leaves the uncommitted diff with the view's mode and
/// the unstaged diff without it. When reconcile fixes the unstaged diff, only
/// the secondary's changed range tells listeners that the status changed.
#[gpui::test]
async fn test_git_store_window_keeps_cached_secondary_status_current(
    cx: &mut gpui::TestAppContext,
) {
    override_test_settings(cx);
    let head_text = "foo(1);\nbar();\n";
    let index_text = "foo(2);\nbar();\n";
    let buffer_text = "foo(2);  \nbar();\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        buffer_text.to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let unstaged_diff =
        cx.new(|cx| BufferDiff::new_with_base_text(index_text, &buffer_snapshot, cx));
    let uncommitted_diff = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head_text, &buffer_snapshot, cx);
        diff.set_secondary_diff(unstaged_diff.clone(), cx);
        diff
    });
    cx.run_until_parked();
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    let (cached, _subscription) =
        track_cached_status(&uncommitted_diff, &buffer_snapshot, filter, cx);
    let viewer = cx.new(|_| ());

    let unstaged_task = override_test_start_recalculation(&unstaged_diff, &buffer_snapshot, cx);
    let unstaged_update = override_test_finish_in_background(unstaged_task, cx);
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    let uncommitted_task =
        override_test_start_recalculation(&uncommitted_diff, &buffer_snapshot, cx);
    let uncommitted_update = override_test_finish_in_background(uncommitted_task, cx);
    let unstaged_range = unstaged_diff.update(cx, |diff, cx| {
        diff.set_snapshot_with_secondary(unstaged_update, None, true, cx)
    });
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_snapshot_with_secondary(uncommitted_update, unstaged_range, true, cx)
    });
    cx.run_until_parked();
    let cached_settled = *cached.borrow();
    let live = live_status(&uncommitted_diff, &buffer_snapshot, filter, cx);
    assert_eq!(
        cached_settled, live,
        "a listener keeps a stale secondary status"
    );
}

/// An unstaged-changes view that follows settings is registered on the shared unstaged diff but
/// does not make it own overrides. In git_store's window the uncommitted diff's reconcile applies
/// the unstaged update itself, so the uncommitted diff reports the secondary status change.
#[gpui::test]
async fn test_shared_unstaged_diff_keeps_cached_secondary_status_current(
    cx: &mut gpui::TestAppContext,
) {
    override_test_settings(cx);
    let head_text = "foo(1);\nbar();\n";
    let index_text = "foo(2);\nbar();\n";
    let buffer_text = "foo(2);  \nbar();\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        buffer_text.to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let unstaged_diff =
        cx.new(|cx| BufferDiff::new_with_base_text(index_text, &buffer_snapshot, cx));
    let uncommitted_diff = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head_text, &buffer_snapshot, cx);
        diff.set_secondary_diff(unstaged_diff.clone(), cx);
        diff
    });
    cx.run_until_parked();
    // The unstaged-changes view follows settings, which still registers it.
    let unstaged_viewer = cx.new(|_| ());
    unstaged_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            unstaged_viewer.downgrade().into(),
            WhitespaceDiffFilter::Disabled,
            cx,
        )
    });
    cx.run_until_parked();
    let filter = WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace);
    let (cached, _subscription) =
        track_cached_status(&uncommitted_diff, &buffer_snapshot, filter, cx);
    let viewer = cx.new(|_| ());

    let unstaged_task = override_test_start_recalculation(&unstaged_diff, &buffer_snapshot, cx);
    let unstaged_update = override_test_finish_in_background(unstaged_task, cx);
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    let uncommitted_task =
        override_test_start_recalculation(&uncommitted_diff, &buffer_snapshot, cx);
    let uncommitted_update = override_test_finish_in_background(uncommitted_task, cx);
    let unstaged_range = unstaged_diff.update(cx, |diff, cx| {
        diff.set_snapshot_with_secondary(unstaged_update, None, true, cx)
    });
    uncommitted_diff.update(cx, |diff, cx| {
        diff.set_snapshot_with_secondary(uncommitted_update, unstaged_range, true, cx)
    });
    cx.run_until_parked();
    let cached_settled = *cached.borrow();
    let live = live_status(&uncommitted_diff, &buffer_snapshot, filter, cx);
    assert_eq!(
        cached_settled, live,
        "a listener keeps a stale secondary status"
    );
}

/// The split view maps a selection or an excerpt anchor out of the base text through the view's
/// whitespace filter, then hands the result to `point_to_offset` and `anchor_before`, which reject
/// a point past the end of its row. Two rows that are whitespace equivalent but differ in length
/// make the mapping land past the buffer row's end, so it has to come back on the row: base row 0
/// is "a b", seven columns, and the buffer's equivalent row is "a b", three.
#[gpui::test]
async fn test_base_text_point_maps_onto_a_shorter_equivalent_row(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let base_text = "a     b\nrest\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        "a b\nrest\n".to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let diff = cx.new(|cx| BufferDiff::new_with_base_text(base_text, &buffer_snapshot, cx));
    let viewer = cx.new(|_| ());
    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    cx.run_until_parked();

    let mapped = |filter: WhitespaceDiffFilter, cx: &mut gpui::TestAppContext| {
        diff.read_with(cx, |diff, cx| {
            diff.snapshot(cx)
                .view(filter)
                .base_text_point_to_buffer_point(Point::new(0, 7), &buffer_snapshot)
        })
    };

    assert_eq!(
        mapped(
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx
        ),
        Point::new(0, 3),
        "the end of a whitespace equivalent base row maps to the end of the shorter buffer row"
    );

    // The row's own token, not the row's end: 'b' sits at base column 6 and at
    // buffer column 2, so a selection of it on the left has to come back as a
    // selection of it on the right rather than as an empty one.
    let token_mapped = |column: u32, cx: &mut gpui::TestAppContext| {
        diff.read_with(cx, |diff, cx| {
            diff.snapshot(cx)
                .view(WhitespaceDiffFilter::Override(
                    WhitespaceDiffMode::IgnoreWhitespace,
                ))
                .base_text_point_to_buffer_point(Point::new(0, column), &buffer_snapshot)
        })
    };
    assert_eq!(token_mapped(6, cx), Point::new(0, 2), "'b' maps to 'b'");

    // The two rows are one visible hunk under the default mode, so the point is inside a hunk and
    // the patch's own mapping is the answer: main returns the hunk's start on the other side, and
    // remapping the column here would be a change the whitespace modes did not ask for.
    let raw_mapped = |column: u32, cx: &mut gpui::TestAppContext| {
        diff.read_with(cx, |diff, cx| {
            diff.snapshot(cx)
                .view(WhitespaceDiffFilter::Disabled)
                .base_text_point_to_buffer_point(Point::new(0, column), &buffer_snapshot)
        })
    };
    assert_eq!(
        raw_mapped(6, cx),
        Point::new(0, 0),
        "inside a visible hunk the mapping is the hunk's start, as on main"
    );
    assert_eq!(
        raw_mapped(7, cx),
        Point::new(0, 0),
        "the row is one hunk, so every column in it maps to the hunk's start"
    );
    assert_eq!(token_mapped(0, cx), Point::new(0, 0), "'a' maps to 'a'");
    let mut previous_column = 0;
    for column in 0..=7u32 {
        let mapped_column = token_mapped(column, cx).column;
        assert!(
            mapped_column >= previous_column,
            "the mapping is not monotone: base column {column} went to {mapped_column} after {previous_column}"
        );
        previous_column = mapped_column;
    }

    for filter in [
        WhitespaceDiffFilter::Disabled,
        WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
    ] {
        let point = mapped(filter, cx);
        assert_eq!(
            point,
            buffer_snapshot.clip_point(point, Bias::Left),
            "the mapping handed back a point the buffer does not have: {point:?}"
        );
    }
}

/// A base row that differs from the buffer's only in its leading whitespace has to map column to
/// column by token, while a row that really changed keeps the mapping the patch gives it.
#[gpui::test]
async fn test_leading_whitespace_row_maps_token_to_token(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let base_text = "    one\ntwo\nthree\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        "one\ntwo\nTHREE\n".to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let diff = cx.new(|cx| BufferDiff::new_with_base_text(base_text, &buffer_snapshot, cx));
    let viewer = cx.new(|_| ());
    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    cx.run_until_parked();

    let mapped = |point: Point, cx: &mut gpui::TestAppContext| {
        diff.read_with(cx, |diff, cx| {
            diff.snapshot(cx)
                .view(WhitespaceDiffFilter::Override(
                    WhitespaceDiffMode::IgnoreWhitespace,
                ))
                .base_text_point_to_buffer_point(point, &buffer_snapshot)
        })
    };

    assert_eq!(
        mapped(Point::new(0, 4), cx),
        Point::new(0, 0),
        "the start of 'one' maps to the start of 'one'"
    );
    assert_eq!(
        mapped(Point::new(0, 7), cx),
        Point::new(0, 3),
        "the end of 'one' maps to the end of 'one'"
    );
    assert_eq!(
        mapped(Point::new(1, 3), cx),
        Point::new(1, 3),
        "an unchanged row maps to itself"
    );
}

#[test]
fn test_column_between_equivalent_rows_keeps_the_matching_token() {
    use crate::diff_projection::column_between_equivalent_rows;

    assert_eq!(column_between_equivalent_rows("a     b", "a b", 6), Some(2));
    assert_eq!(column_between_equivalent_rows("a     b", "a b", 7), Some(3));
    assert_eq!(column_between_equivalent_rows("a     b", "a b", 0), Some(0));
    assert_eq!(column_between_equivalent_rows("a b", "a     b", 2), Some(6));
    // A column in a gap goes as far into the other row's gap as that gap
    // reaches, which is what keeps the mapping monotone.
    assert_eq!(column_between_equivalent_rows("a     b", "a b", 1), Some(1));
    assert_eq!(column_between_equivalent_rows("a     b", "a b", 3), Some(2));
    assert_eq!(column_between_equivalent_rows("a     b", "a b", 5), Some(2));
    // Rows holding different tokens are not equivalent, so the caller keeps the
    // mapping it already has.
    assert_eq!(column_between_equivalent_rows("three", "THREE", 0), None);
    // A multibyte character keeps its own byte span on both sides.
    assert_eq!(
        column_between_equivalent_rows("f( a ); \u{3b2}", "f(a); \u{3b2}", 8),
        Some(6)
    );
    assert_eq!(
        column_between_equivalent_rows("f( a ); \u{3b2}", "f(a); \u{3b2}", 9),
        Some(7)
    );
    // Rows holding nothing but whitespace map into each other's length.
    assert_eq!(column_between_equivalent_rows("   ", " ", 2), Some(1));
    assert_eq!(column_between_equivalent_rows("", "", 0), Some(0));
}

/// Permalinks map a selection to the base text through the view's whitespace filter. Inside one raw
/// hunk that mixes a whitespace-only edit with an added line, the filtered mapping must point at
/// the added line's position in the base text rather than at the start of the raw hunk.
#[gpui::test]
async fn test_buffer_point_to_base_text_point_follows_whitespace_filter(
    cx: &mut gpui::TestAppContext,
) {
    override_test_settings(cx);
    let base_text = "alpha\n    beta\ngamma\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        "alpha\n  beta  \nadded\ngamma\n".to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let diff = cx.new(|cx| BufferDiff::new_with_base_text(base_text, &buffer_snapshot, cx));
    let viewer = cx.new(|_| ());
    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx,
        );
    });
    cx.run_until_parked();
    let base_row = |filter: WhitespaceDiffFilter, cx: &mut gpui::TestAppContext| {
        diff.read_with(cx, |diff, cx| {
            diff.snapshot(cx)
                .view(filter)
                .buffer_point_to_base_text_point(Point::new(2, 0), &buffer_snapshot)
                .row
        })
    };

    assert_eq!(
        base_row(WhitespaceDiffFilter::Disabled, cx),
        1,
        "the raw hunk replaces base row 1 as a whole"
    );
    assert_eq!(
        base_row(
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            cx
        ),
        2,
        "with whitespace ignored, `added` sits after the base's `beta` line"
    );
}

/// Unstaging a deletion that follows a hidden whitespace-only index line
/// compares that line with the HEAD text around the deletion. The comparison
/// must not cut through a multi-byte character in HEAD.
#[gpui::test]
async fn test_unstage_deletion_after_hidden_blank_line_near_multibyte_text(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::BorrowAppContext as _;
    use settings::SettingsStore;

    cx.update(|cx| {
        let store = SettingsStore::new(cx, &settings::default_settings());
        cx.set_global(store);
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(r#"{"whitespace_diff_mode": "ignore_whitespace"}"#, cx)
                .unwrap();
        });
    });

    // The deletion of `let b = 2;` is staged; the blank line only gained
    // spaces, which ignore_whitespace hides.
    let head = "let café = 1;é\n\nlet b = 2;\nc = 3;\n";
    let index = "let café = 1;é\n  \nc = 3;\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        index.to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let unstaged = cx.new(|cx| BufferDiff::new_with_base_text(index, &buffer_snapshot, cx));
    let _unstaged_view = open_settings_view(&unstaged, cx);
    cx.run_until_parked();
    let uncommitted = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head, &buffer_snapshot, cx);
        diff.set_secondary_diff(unstaged.clone(), cx);
        diff
    });
    let _uncommitted_view = open_settings_view(&uncommitted, cx);
    cx.run_until_parked();
    let unstaged_snapshot = unstaged.read_with(cx, |diff, cx| diff.snapshot(cx));
    let uncommitted_snapshot = uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
    let hunks: Vec<_> = uncommitted_snapshot
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks(&buffer_snapshot)
        .collect();
    assert_eq!(
        hunks
            .iter()
            .map(|hunk| &head[hunk.diff_base_byte_range.clone()])
            .collect::<Vec<_>>(),
        ["let b = 2;\n"],
        "only the deleted line is visible"
    );

    let (edits, _) = ready_views(
        &uncommitted_snapshot,
        &unstaged_snapshot,
        WhitespaceDiffFilter::FollowSettings,
    )
    .map(|(uncommitted, unstaged)| {
        IndexEditRequest {
            uncommitted,
            unstaged,
            hunks: &hunks,
            buffer: &buffer_snapshot,
            stage: false,
            file_exists: true,
        }
        .compute()
    })
    .unwrap();
    let mut new_index = index.to_string();
    for (range, replacement) in edits.unwrap_or_default().iter().rev() {
        new_index.replace_range(range.clone(), replacement);
    }
    assert_eq!(
        new_index, "let café = 1;é\n  \nlet b = 2;\nc = 3;\n",
        "unstaging restores the deleted line and keeps the index's own blank line"
    );
}

/// The settings documentation says every mode except `none` ignores a change
/// to only the newline at the end of a file.
#[gpui::test]
async fn test_only_none_shows_a_final_newline_change(cx: &mut gpui::TestAppContext) {
    use gpui::BorrowAppContext as _;
    use settings::SettingsStore;

    cx.update(|cx| {
        let store = SettingsStore::new(cx, &settings::default_settings());
        cx.set_global(store);
    });
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        "let a = 1;\n".to_string(),
    );
    let buffer_snapshot = buffer.snapshot();
    let visible_hunks = |mode: &str, cx: &mut gpui::TestAppContext| {
        let settings = format!(r#"{{"whitespace_diff_mode": "{mode}"}}"#);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.set_user_settings(&settings, cx).unwrap();
            });
        });
        let diff = cx.new(|cx| BufferDiff::new_with_base_text("let a = 1;", &buffer_snapshot, cx));
        let _diff_view = open_settings_view(&diff, cx);
        cx.run_until_parked();
        diff.read_with(cx, |diff, cx| {
            diff.snapshot(cx)
                .view(WhitespaceDiffFilter::FollowSettings)
                .hunks(&buffer_snapshot)
                .count()
        })
    };
    assert_eq!(visible_hunks("none", cx), 1);
    assert_eq!(visible_hunks("trim_whitespace", cx), 0);
    assert_eq!(visible_hunks("ignore_whitespace", cx), 0);
    assert_eq!(visible_hunks("ignore_whitespace_and_empty_lines", cx), 0);
}

/// The line shapes the whitespace modes disagree about: indentation, trailing
/// whitespace, blank and whitespace-only lines, reflowed calls, accented and
/// multibyte words, and non-breaking spaces beside ordinary ones.
const GUARDRAIL_LINES: &[&str] = &[
    "foo(a);\n",
    "    foo(a);\n",
    "foo(a);  \n",
    "\tfoo(a);\n",
    "foo( a );\n",
    "foo(b);\n",
    "\n",
    "   \n",
    "bar(x, y);\n",
    "bar(\n    x,\n    y\n);\n",
    "bar(x,\n  y);\n",
    "baz();\n",
    "  baz();\n",
    "qux\n",
    "q ux\n",
    "café = 1;\n",
    "let β = 2;\n",
    "a\u{a0}b\n",
    "a \u{a0}b\n",
    "café\u{a0}β = 3;  \n",
];

const GUARDRAIL_MODES: &[WhitespaceDiffMode] = &[
    WhitespaceDiffMode::None,
    WhitespaceDiffMode::TrimWhitespace,
    WhitespaceDiffMode::IgnoreWhitespace,
    WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
];

fn guardrail_mode_name(mode: WhitespaceDiffMode) -> &'static str {
    match mode {
        WhitespaceDiffMode::None => "none",
        WhitespaceDiffMode::TrimWhitespace => "trim_whitespace",
        WhitespaceDiffMode::IgnoreWhitespace => "ignore_whitespace",
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines => "ignore_whitespace_and_empty_lines",
    }
}

fn guardrail_line(rng: &mut StdRng) -> &'static str {
    GUARDRAIL_LINES[rng.random_range(0..GUARDRAIL_LINES.len())]
}

fn set_guardrail_mode(mode: WhitespaceDiffMode, cx: &mut gpui::TestAppContext) {
    override_test_set_user_mode(guardrail_mode_name(mode), cx);
}

fn generate_guardrail_text(rng: &mut StdRng, line_count: usize) -> String {
    (0..line_count).map(|_| guardrail_line(rng)).collect()
}

/// Turns a generated HEAD into a worktree that differs in the ways the modes
/// are meant to see through, plus real content changes.
fn mutate_guardrail_text(rng: &mut StdRng, text: &str) -> String {
    let mut lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
    for _ in 0..rng.random_range(1..=5) {
        if lines.is_empty() {
            lines.push(guardrail_line(rng).to_string());
            continue;
        }
        let index = rng.random_range(0..lines.len());
        match rng.random_range(0..9) {
            0 => lines[index] = format!("  {}", lines[index]),
            1 => lines[index] = lines[index].replace('\n', "  \n"),
            2 => lines.insert(index, guardrail_line(rng).to_string()),
            3 => {
                lines.remove(index);
            }
            4 => lines[index] = lines[index].replace(", ", ",\n  "),
            5 => lines[index] = lines[index].replace('a', "b"),
            6 => {
                let trimmed = lines[index].trim_start().to_string();
                lines[index] = if trimmed.is_empty() {
                    "\n".to_string()
                } else {
                    trimmed
                };
            }
            // A space added beside a non-breaking space is a formatting change
            // the ignore modes must see through; turning an ordinary space into
            // a non-breaking one is a content change they must keep.
            7 => lines[index] = lines[index].replace('\u{a0}', " \u{a0}"),
            _ => lines[index] = lines[index].replace(' ', "\u{a0}"),
        }
    }
    lines.concat()
}

fn apply_guardrail_edits(base: &str, edits: &[(Range<usize>, Arc<str>)]) -> String {
    let mut rope = Rope::from(base);
    for (range, text) in edits.iter().rev() {
        rope.replace(range.clone(), text);
    }
    rope.to_string()
}

/// Stage or unstage visible hunks in one call and give back the index that results. `positions`
/// picks hunks by their order in the view; `None` takes every hunk the view shows.
fn guardrail_index_after(
    head: &str,
    index: &str,
    snapshot: &text::BufferSnapshot,
    stage: bool,
    positions: Option<&[usize]>,
    cx: &mut gpui::TestAppContext,
) -> String {
    let filter = WhitespaceDiffFilter::FollowSettings;
    let diffs = guardrail_diffs(head, index, snapshot, cx);
    let hunks: Vec<_> = diffs.uncommitted.view(filter).hunks(snapshot).collect();
    let chosen: Vec<_> = match positions {
        Some(positions) => {
            let chosen: Vec<_> = positions
                .iter()
                .filter_map(|&position| hunks.get(position))
                .cloned()
                .collect();
            assert_eq!(
                chosen.len(),
                positions.len(),
                "asked for {positions:?} of {} visible hunks",
                hunks.len()
            );
            chosen
        }
        None => hunks,
    };
    let (edits, _) = ready_views(&diffs.uncommitted, &diffs.unstaged, filter)
        .map(|(uncommitted, unstaged)| {
            IndexEditRequest {
                uncommitted,
                unstaged,
                hunks: &chosen,
                buffer: snapshot,
                stage,
                file_exists: true,
            }
            .compute()
        })
        .expect("both diffs hold the requested mode");
    let Some(edits) = edits else {
        panic!(
            "computing the {} edits gave nothing for index={index:?}",
            if stage { "staging" } else { "unstaging" }
        );
    };
    apply_guardrail_edits(index, &edits)
}

/// Opens a view that follows settings on `diff`, as a diff view does, so the diff computes the mode
/// the settings name. The view stays open while the returned entity lives.
fn open_settings_view(diff: &Entity<BufferDiff>, cx: &mut gpui::TestAppContext) -> Entity<()> {
    let viewer = cx.new(|_| ());
    diff.update(cx, |diff, cx| {
        diff.set_viewer_whitespace_filter(
            viewer.downgrade().into(),
            WhitespaceDiffFilter::FollowSettings,
            cx,
        );
    });
    viewer
}

struct GuardrailDiffs {
    uncommitted: BufferDiffSnapshot,
    unstaged: BufferDiffSnapshot,
}

/// The pair a staging action reads: the uncommitted diff (HEAD to worktree)
/// with the unstaged diff (index to worktree) as its secondary.
fn guardrail_diffs(
    head: &str,
    index: &str,
    snapshot: &text::BufferSnapshot,
    cx: &mut gpui::TestAppContext,
) -> GuardrailDiffs {
    let unstaged = cx.new(|cx| BufferDiff::new_with_base_text(index, snapshot, cx));
    let uncommitted = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head, snapshot, cx);
        diff.set_secondary_diff(unstaged.clone(), cx);
        diff
    });
    let _view = open_settings_view(&uncommitted, cx);
    cx.run_until_parked();
    GuardrailDiffs {
        uncommitted: uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx)),
        unstaged: unstaged.read_with(cx, |diff, cx| diff.snapshot(cx)),
    }
}

/// The hunks a view shows for `base` against `snapshot`, in the mode the settings currently name.
fn guardrail_visible_hunks(
    base: &str,
    snapshot: &text::BufferSnapshot,
    cx: &mut gpui::TestAppContext,
) -> Vec<(Range<Point>, Range<usize>)> {
    let diff = cx.new(|cx| BufferDiff::new_with_base_text(base, snapshot, cx));
    let _view = open_settings_view(&diff, cx);
    cx.run_until_parked();
    let diff_snapshot = diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    diff_snapshot
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks(snapshot)
        .map(|hunk| (hunk.range, hunk.diff_base_byte_range))
        .collect()
}

/// The worktree that results from restoring every hunk a view shows, which is
/// what the editor's restore action writes: HEAD's text over the hunk's own
/// buffer range, applied back to front so the offsets stay valid.
fn guardrail_restore_all(
    head: &str,
    worktree: &str,
    snapshot: &text::BufferSnapshot,
    cx: &mut gpui::TestAppContext,
) -> String {
    let diff = cx.new(|cx| BufferDiff::new_with_base_text(head, snapshot, cx));
    let _view = open_settings_view(&diff, cx);
    cx.run_until_parked();
    let diff_snapshot = diff.read_with(cx, |diff, cx| diff.snapshot(cx));
    let replacements: Vec<(Range<usize>, String)> = diff_snapshot
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks(snapshot)
        .map(|hunk| {
            (
                hunk.buffer_range.to_offset(snapshot),
                head[hunk.diff_base_byte_range].to_string(),
            )
        })
        .collect();
    let mut restored = worktree.to_string();
    for (range, text) in replacements.iter().rev() {
        restored.replace_range(range.clone(), text);
    }
    restored
}

/// The hunks a view shows for a base text set through the production path,
/// which normalizes line endings before any mode sees them.
async fn guardrail_hunks_with_base_text(
    base_text: &str,
    snapshot: &text::BufferSnapshot,
    cx: &mut gpui::TestAppContext,
) -> Vec<(Range<Point>, Range<usize>)> {
    let diff = cx.new(|cx| BufferDiff::new(snapshot, None, None, cx));
    let _view = open_settings_view(&diff, cx);
    diff.update(cx, |diff, cx| {
        diff.set_base_text(Some(Arc::from(base_text)), snapshot.clone(), cx)
    })
    .await;
    cx.run_until_parked();
    let diff_snapshot = diff.update(cx, |diff, cx| diff.snapshot(cx));
    diff_snapshot
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks(snapshot)
        .map(|hunk| (hunk.range, hunk.diff_base_byte_range))
        .collect()
}

fn guardrail_case(rng: &mut StdRng) -> (String, String) {
    let line_count = rng.random_range(1..8);
    let head = generate_guardrail_text(rng, line_count);
    let worktree = mutate_guardrail_text(rng, &head);
    (head, worktree)
}

/// Invariant I4: mapping a point between the base text and the buffer through the view's whitespace
/// filter gives a point the target actually has, in both directions, and never reorders two points
/// that were already in order. Rows the filter treats as equivalent hold the same tokens on both
/// sides, so a column inside a token lands inside that same token rather than past the row's end,
/// which is what keeps a selection on one side a selection on the other.
#[gpui::test(iterations = 10)]
async fn test_point_mapping_is_valid_and_monotone_in_every_mode(
    cx: &mut gpui::TestAppContext,
    mut rng: StdRng,
) {
    override_test_settings(cx);
    for &mode in GUARDRAIL_MODES {
        set_guardrail_mode(mode, cx);
        let (head, worktree) = guardrail_case(&mut rng);
        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            worktree.clone(),
        );
        let snapshot = buffer.snapshot();
        let filter = WhitespaceDiffFilter::FollowSettings;
        let diffs = guardrail_diffs(&head, &head, &snapshot, cx);
        let mode_name = guardrail_mode_name(mode);

        // Three columns per row, in order: the start, the middle and the end.
        let sampled_columns = |line_len: u32| {
            let mut columns = vec![0, line_len / 2, line_len];
            columns.dedup();
            columns
        };

        let diff_snapshot = diffs.uncommitted;
        let base = diff_snapshot.base_text();
        {
            let mut previous: Option<Point> = None;
            for row in 0..=base.max_point().row {
                for column in sampled_columns(base.line_len(row)) {
                    // Half a row's byte length can land inside a multibyte char,
                    // so the sample is clipped to a point the base text has.
                    let point = base.clip_point(Point::new(row, column), Bias::Left);
                    let mapped = diff_snapshot
                        .view(filter)
                        .base_text_point_to_buffer_point(point, &snapshot);
                    assert_eq!(
                        mapped,
                        snapshot.clip_point(mapped, Bias::Left),
                        "mode {mode_name} mapped base {point:?} to {mapped:?}, \
                         which the buffer does not have\nhead={head:?}\nworktree={worktree:?}"
                    );
                    if let Some(previous) = previous {
                        assert!(
                            previous <= mapped,
                            "mode {mode_name} mapped base {point:?} to {mapped:?}, \
                             before the {previous:?} an earlier point mapped to\n\
                             head={head:?}\nworktree={worktree:?}"
                        );
                    }
                    previous = Some(mapped);
                }
            }

            previous = None;
            for row in 0..=snapshot.max_point().row {
                for column in sampled_columns(snapshot.line_len(row)) {
                    let point = snapshot.clip_point(Point::new(row, column), Bias::Left);
                    let mapped = diff_snapshot
                        .view(filter)
                        .buffer_point_to_base_text_point(point, &snapshot);
                    assert_eq!(
                        mapped,
                        base.clip_point(mapped, Bias::Left),
                        "mode {mode_name} mapped buffer {point:?} back to {mapped:?}, \
                         which the base text does not have\nhead={head:?}\nworktree={worktree:?}"
                    );
                    if let Some(previous) = previous {
                        assert!(
                            previous <= mapped,
                            "mode {mode_name} mapped buffer {point:?} back to {mapped:?}, \
                             before the {previous:?} an earlier point mapped to\n\
                             head={head:?}\nworktree={worktree:?}"
                        );
                    }
                    previous = Some(mapped);
                }
            }

            // A row a visible hunk covers is the patch's to map, as it is on main, so the token
            // rule is checked only on the rows between hunks, where the filter treats the two sides
            // as equivalent. The base row a hunk ends at is already the next hunk-free row, so that
            // end is exclusive and the row right after each hunk is still checked.
            let hunk_base_rows: Vec<(u32, u32)> = diff_snapshot
                .view(filter)
                .hunks(&snapshot)
                .map(|hunk| {
                    (
                        base.offset_to_point(hunk.diff_base_byte_range.start).row,
                        base.offset_to_point(hunk.diff_base_byte_range.end).row,
                    )
                })
                .collect();

            // A matched token maps to the same token: where the two rows the mapping pairs hold the
            // same tokens in the same order, the start of each token on one side maps to the start
            // of that token on the other, so a selection of one token stays a selection of it.
            for row in 0..=base.max_point().row {
                let Some(from_row) = test_row_text(base, row) else {
                    continue;
                };
                let row_start = diff_snapshot
                    .view(filter)
                    .base_text_point_to_buffer_point(Point::new(row, 0), &snapshot);
                let inside_a_visible_hunk = hunk_base_rows
                    .iter()
                    .any(|&(start, end)| start <= row && row < end);
                if inside_a_visible_hunk {
                    continue;
                }
                let Some(to_row) = test_row_text(&snapshot, row_start.row) else {
                    continue;
                };
                let from_tokens = test_token_ranges(&from_row);
                let to_tokens = test_token_ranges(&to_row);
                let equivalent = from_tokens.len() == to_tokens.len()
                    && from_tokens
                        .iter()
                        .map(|&(start, end)| &from_row[start..end])
                        .eq(to_tokens.iter().map(|&(start, end)| &to_row[start..end]));
                if !equivalent {
                    continue;
                }
                for (from_token, to_token) in from_tokens.iter().zip(to_tokens.iter()) {
                    let point = Point::new(row, from_token.0 as u32);
                    let mapped = diff_snapshot
                        .view(filter)
                        .base_text_point_to_buffer_point(point, &snapshot);
                    assert_eq!(
                        mapped,
                        Point::new(row_start.row, to_token.0 as u32),
                        "mode {mode_name} mapped the start of a token at base {point:?} \
                         to {mapped:?}, not to the start of the same token on the other \
                         side\nhead={head:?}\nworktree={worktree:?}"
                    );
                }
            }
        }
    }
}

/// The reported case where a mapped point landed past a line's end: in the mode that also ignores
/// empty lines, base "f(a);\n\u{3b2}\nend\n" against "f(\na\n);\nx\nend\n" put base (1,2), the end
/// of the two-byte character, at column 2 of the one-byte line "x". Every point of that pair must
/// map to a point its target line has, in order, in both directions.
#[gpui::test]
async fn test_multibyte_row_maps_onto_a_shorter_line(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    set_guardrail_mode(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines, cx);
    let head = "f(a);\n\u{3b2}\nend\n";
    let worktree = "f(\na\n);\nx\nend\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();
    let filter = WhitespaceDiffFilter::FollowSettings;
    let diffs = guardrail_diffs(head, head, &snapshot, cx);
    let diff_snapshot = diffs.uncommitted;
    let base = diff_snapshot.base_text();

    let mut previous: Option<Point> = None;
    for row in 0..=base.max_point().row {
        for column in 0..=base.line_len(row) {
            let point = base.clip_point(Point::new(row, column), Bias::Left);
            let mapped = diff_snapshot
                .view(filter)
                .base_text_point_to_buffer_point(point, &snapshot);
            assert_eq!(
                mapped,
                snapshot.clip_point(mapped, Bias::Left),
                "base {point:?} mapped to {mapped:?}, which the buffer does not have"
            );
            if let Some(previous) = previous {
                assert!(
                    previous <= mapped,
                    "base {point:?} mapped to {mapped:?}, before the earlier {previous:?}"
                );
            }
            previous = Some(mapped);
        }
    }

    let mut previous: Option<Point> = None;
    for row in 0..=snapshot.max_point().row {
        for column in 0..=snapshot.line_len(row) {
            let point = Point::new(row, column);
            let mapped = diff_snapshot
                .view(filter)
                .buffer_point_to_base_text_point(point, &snapshot);
            assert_eq!(
                mapped,
                base.clip_point(mapped, Bias::Left),
                "buffer {point:?} mapped back to {mapped:?}, which the base text does not have"
            );
            if let Some(previous) = previous {
                assert!(
                    previous <= mapped,
                    "buffer {point:?} mapped back to {mapped:?}, before the earlier {previous:?}"
                );
            }
            previous = Some(mapped);
        }
    }
}

/// In the mode that also ignores empty lines, the row right after a visible hunk
/// still maps token to token. Base "bar(x, y);" against an indented
/// "  bar(x, y);" puts the token that starts at base column 0 at buffer column 2,
/// because the patch's edit for the changed row above ends where this row begins.
#[gpui::test]
async fn test_row_after_a_hunk_maps_token_to_token(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    set_guardrail_mode(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines, cx);
    let head = "   \nbaz();\nbar(x, y);\na\u{a0}b\na \u{a0}b\nbar(x, y);\n";
    let worktree = "   \nbbz();\n  bar(x, y);\na\u{a0}b\na \u{a0}b\nbar(x, y);\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();
    let filter = WhitespaceDiffFilter::FollowSettings;
    let diffs = guardrail_diffs(head, head, &snapshot, cx);
    let diff_snapshot = diffs.uncommitted;

    let first_token = diff_snapshot
        .view(filter)
        .base_text_point_to_buffer_point(Point::new(2, 0), &snapshot);
    assert_eq!(
        first_token,
        Point::new(2, 2),
        "the token starting the row right after the hunk"
    );

    let second_token = diff_snapshot
        .view(filter)
        .base_text_point_to_buffer_point(Point::new(2, 5), &snapshot);
    assert_eq!(
        second_token,
        Point::new(2, 7),
        "column 5 of that base row, the comma inside its first token"
    );
}

/// The start of a row and a point inside that same row map to the same base point when the row
/// starts a hunk that touches the hunk before it, in the mode that also ignores empty lines. Buffer
/// (2,0) starts that row and buffer (2,4) lies inside it, so both must read the same patch. Without
/// the step back over touching hunks, the collapsed prefix edit touches that hunk, the merge
/// swallows it, and the point inside maps to the start of the base text instead.
#[gpui::test]
async fn test_points_in_a_touching_hunk_run_map_to_the_same_base_point(
    cx: &mut gpui::TestAppContext,
) {
    override_test_settings(cx);
    set_guardrail_mode(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines, cx);
    let head = "   \nfoo(a);\nlet β = 2;\n";
    let worktree = "foo(a);  \n   \n  foo(a);\n\n    let  β  =  2;\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();
    let filter = WhitespaceDiffFilter::FollowSettings;
    let diffs = guardrail_diffs(head, head, &snapshot, cx);
    let diff_snapshot = diffs.uncommitted;

    let hunk_start = diff_snapshot
        .view(filter)
        .buffer_point_to_base_text_point(Point::new(2, 0), &snapshot);
    assert_eq!(
        hunk_start,
        Point::new(2, 0),
        "the start of the row whose hunk touches the hunk before it"
    );

    let inside_hunk = diff_snapshot
        .view(filter)
        .buffer_point_to_base_text_point(Point::new(2, 4), &snapshot);
    assert_eq!(
        inside_hunk,
        Point::new(2, 0),
        "a point inside that same row, which must not fall back to the start of the base"
    );
}

/// Where a shown hunk touches a hidden block before it, in the mode that also ignores empty lines,
/// the start of the hunk's first row must map to the hunk's own base rows, as the start of any
/// other hunk does, not to the hidden block's. HEAD's call wrapped over rows 0 to 2 is hidden
/// beside buffer row 0, and the changed call on buffer row 1 is the shown hunk, HEAD row 3.
#[gpui::test]
async fn test_point_after_a_hidden_block_maps_to_its_own_hunk(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    set_guardrail_mode(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines, cx);
    let head = "f(\n    a\n);\nold_hunk_2();\nafter();\n";
    let worktree = "f(a);\nnew_hunk_2();\nafter();\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();
    let diffs = guardrail_diffs(head, head, &snapshot, cx);
    let view = diffs.uncommitted.view(WhitespaceDiffFilter::FollowSettings);

    let shown_rows: Vec<_> = view.hunks(&snapshot).map(|hunk| hunk.range).collect();
    assert_eq!(
        shown_rows,
        [Point::new(1, 0)..Point::new(2, 0)],
        "only the changed call shows"
    );
    assert_eq!(
        view.buffer_point_to_base_text_range(Point::new(1, 0), &snapshot),
        Point::new(3, 0)..Point::new(4, 0),
        "the start of the shown hunk maps to HEAD's changed call"
    );
}

/// Read one row of a snapshot as text. The tests own this rather than sharing
/// the product's row reader, so a bug there cannot hide a bug in the mapping.
fn test_row_text(snapshot: &text::BufferSnapshot, row: u32) -> Option<String> {
    if row > snapshot.max_point().row {
        return None;
    }
    let start = snapshot.point_to_offset(Point::new(row, 0));
    let end = snapshot.point_to_offset(Point::new(row, snapshot.line_len(row)));
    Some(snapshot.text_for_range(start..end).collect())
}

/// The byte ranges of a row's tokens, in order. Only a space and a tab separate
/// tokens; every other character, a non-breaking space and a newline included, is
/// content. The rule is stated here rather than borrowed from the product's
/// tokenizer, so the two cannot drift together and pass by sharing a bug.
fn test_token_ranges(row: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = None;
    for (index, character) in row.char_indices() {
        if character == ' ' || character == '\t' {
            if let Some(token_start) = start.take() {
                ranges.push((token_start, index));
            }
        } else if start.is_none() {
            start = Some(index);
        }
    }
    if let Some(token_start) = start {
        ranges.push((token_start, row.len()));
    }
    ranges
}

/// Invariant I1: the hunks a view shows are sorted and never overlap, so a consumer can walk them
/// in order and act on one without reaching another. They never touch either, except in the mode
/// that also ignores empty lines: that mode keeps a pure deletion as a hunk of its own beside the
/// visible hunk it abuts so the two stay separately stageable, and the boundary rule in
/// `allow_boundary_touch` is what keeps an action on one of them out of the other. In that mode a
/// pair may touch on either side, because a row the mode hides still takes a buffer row of its own.
#[gpui::test(iterations = 40)]
async fn test_visible_hunks_are_sorted_and_never_overlap(
    cx: &mut gpui::TestAppContext,
    mut rng: StdRng,
) {
    override_test_settings(cx);
    for &mode in GUARDRAIL_MODES {
        set_guardrail_mode(mode, cx);
        let may_touch = mode == WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;
        let (head, worktree) = guardrail_case(&mut rng);
        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            worktree.clone(),
        );
        let snapshot = buffer.snapshot();
        let hunks = guardrail_visible_hunks(&head, &snapshot, cx);
        for window in hunks.windows(2) {
            let (previous_range, previous_base) = &window[0];
            let (next_range, next_base) = &window[1];
            // In the mode that also ignores empty lines a pair may touch on either side. A row the
            // mode hides still takes a buffer row, so a pair can touch in the base while its buffer
            // rows sit a hidden row apart, and the merge rule joins a pair only when both sides
            // touch at once. Every other mode separates hunks on both sides.
            let (rows_apart, base_apart, fault) = if may_touch {
                (
                    previous_range.end <= next_range.start,
                    previous_base.end <= next_base.start,
                    "overlap",
                )
            } else {
                (
                    previous_range.end < next_range.start,
                    previous_base.end < next_base.start,
                    "overlap or touch",
                )
            };
            assert!(
                rows_apart,
                "mode {} shows hunks whose buffer rows {fault}: \
                 {previous_range:?} then {next_range:?}\nhead={head:?}\nworktree={worktree:?}",
                guardrail_mode_name(mode)
            );
            assert!(
                base_apart,
                "mode {} shows hunks whose base bytes {fault}: \
                 {previous_base:?} then {next_base:?}\nhead={head:?}\nworktree={worktree:?}",
                guardrail_mode_name(mode)
            );
        }
    }
}

/// The mode that also ignores empty lines is the only one whose hunks may touch. This is the pair
/// that mode makes when a pure deletion abuts a changed row: the two touch in the buffer, while the
/// base bytes the mode hides keep them a row apart in the base. A consumer that walks the
/// base-range filters has to reach one of them without reaching the other, so a query over one
/// hunk's base bytes returns that hunk alone. A query over the hidden row between them belongs to
/// neither hunk and returns both, because the filter's boundary rule counts a hunk that merely
/// touches the query.
#[gpui::test]
async fn test_touching_hunks_stay_separately_addressable_by_base_range(
    cx: &mut gpui::TestAppContext,
) {
    override_test_settings(cx);
    set_guardrail_mode(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines, cx);

    // Deleting "let a = 1;" leaves a hunk whose buffer range is empty at offset 0, touching the
    // change to "prefix(foo);", whose buffer range starts at 0 too. Their base bytes stay apart:
    // the blank row the mode hides sits between them.
    let head = "let a = 1;\n\nprefix(foo);\nc = 3;\n";
    let worktree = "prefix(bar);\nc = 3;\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();

    let diff = cx.new(|cx| BufferDiff::new_with_base_text(head, &snapshot, cx));
    let _diff_view = open_settings_view(&diff, cx);
    cx.run_until_parked();
    cx.run_until_parked();
    let diff_snapshot = diff.read_with(cx, |diff, cx| diff.snapshot(cx));

    // The filters take the buffer the diff was built against, whose anchors
    // they check each hunk against, not a buffer holding the base text.
    let base_ranges = |query: Range<usize>| -> Vec<Range<usize>> {
        diff_snapshot
            .view(WhitespaceDiffFilter::FollowSettings)
            .hunks_intersecting_base_text_range(query, &snapshot)
            .map(|hunk| hunk.diff_base_byte_range)
            .collect()
    };

    assert_eq!(
        base_ranges(0..11),
        vec![0..11],
        "a query over the first hunk's base bytes reached the one it touches"
    );
    assert_eq!(
        base_ranges(12..25),
        vec![12..25],
        "a query over the second hunk's base bytes reached the one it touches"
    );
    assert_eq!(
        base_ranges(11..12),
        vec![0..11, 12..25],
        "the hidden blank row between the two hunks belongs to neither"
    );
    assert_eq!(base_ranges(0..25), vec![0..11, 12..25]);
    assert_eq!(
        base_ranges(26..32),
        Vec::<Range<usize>>::new(),
        "a query past both hunks kept the last of the touching pair"
    );

    let reversed: Vec<Range<usize>> = diff_snapshot
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks_intersecting_base_text_range_rev(0..25, &snapshot)
        .map(|hunk| hunk.diff_base_byte_range)
        .collect();
    assert_eq!(
        reversed,
        vec![12..25, 0..11],
        "the reverse walk lost or reordered one of the touching pair"
    );
}

/// Invariant I7: staging every hunk a view shows leaves no unstaged hunk that the same view would
/// show, so staging all is complete in the mode the user is looking at.
#[gpui::test(iterations = 40)]
async fn test_staging_every_visible_hunk_leaves_nothing_visible(
    cx: &mut gpui::TestAppContext,
    mut rng: StdRng,
) {
    override_test_settings(cx);
    for &mode in GUARDRAIL_MODES {
        set_guardrail_mode(mode, cx);
        let (head, worktree) = guardrail_case(&mut rng);
        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            worktree.clone(),
        );
        let snapshot = buffer.snapshot();

        let index = guardrail_index_after(&head, &head, &snapshot, true, None, cx);
        let leftover = guardrail_visible_hunks(&index, &snapshot, cx);
        assert!(
            leftover.is_empty(),
            "mode {} left a visible unstaged change after staging every visible hunk: \
             {leftover:?}\nhead={head:?}\nworktree={worktree:?}\nindex={index:?}",
            guardrail_mode_name(mode)
        );
    }
}

/// Invariant I8: restoring every visible hunk leaves no hunk that the same view would show, and
/// unstaging every visible hunk gives HEAD back byte for byte. Unstaging is byte-exact in every
/// mode, because the index it starts from is HEAD itself, so all an unstage edit does is put HEAD's
/// own bytes back where they came from.
#[gpui::test(iterations = 40)]
async fn test_unstage_and_restore_all_are_complete(cx: &mut gpui::TestAppContext, mut rng: StdRng) {
    override_test_settings(cx);
    for &mode in GUARDRAIL_MODES {
        set_guardrail_mode(mode, cx);
        let (head, worktree) = guardrail_case(&mut rng);
        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            worktree.clone(),
        );
        let snapshot = buffer.snapshot();

        let restored_worktree = guardrail_restore_all(&head, &worktree, &snapshot, cx);
        let restored_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            restored_worktree.clone(),
        );
        let still_visible = guardrail_visible_hunks(&head, &restored_buffer.snapshot(), cx);
        assert!(
            still_visible.is_empty(),
            "mode {} left a visible change after restoring every visible hunk: {still_visible:?}\n\
             head={head:?}\nworktree={worktree:?}\nrestored={restored_worktree:?}",
            guardrail_mode_name(mode)
        );

        let index = guardrail_index_after(&head, &head, &snapshot, true, None, cx);
        let restored = guardrail_index_after(&head, &index, &snapshot, false, None, cx);
        assert_eq!(
            restored,
            head,
            "mode {} did not give HEAD back byte for byte when unstaging everything\n\
             head={head:?}\nworktree={worktree:?}\nstaged_index={index:?}\nrestored={restored:?}",
            guardrail_mode_name(mode)
        );
    }
}

/// A deletion whose deleted rows follow a whitespace-only row. The mode that ignores empty lines
/// anchored the hunk's empty side at the previous token's row plus one, which is the
/// whitespace-only row, so both restoring the worktree and unstaging to the index put the deleted
/// line back before that row instead of after it. Neither reorders HEAD's lines any more.
#[gpui::test]
async fn test_deletion_after_a_blank_line_gives_head_back_in_mode_4(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    set_guardrail_mode(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines, cx);
    for (head, worktree) in [
        ("a();\n\nb();\n", "a();\n\n"),
        ("a();\n\nb();\nc();\n", "a();\n\nc();\n"),
        ("a();\nb();\n", "a();\n"),
    ] {
        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            worktree.to_string(),
        );
        let snapshot = buffer.snapshot();

        let restored_worktree = guardrail_restore_all(head, worktree, &snapshot, cx);
        assert_eq!(
            restored_worktree, head,
            "restore reordered HEAD's lines for head={head:?} worktree={worktree:?}"
        );

        let index = guardrail_index_after(head, head, &snapshot, true, None, cx);
        let restored_index = guardrail_index_after(head, &index, &snapshot, false, None, cx);
        assert_eq!(
            restored_index, head,
            "unstage reordered HEAD's lines for head={head:?} worktree={worktree:?}\n\
             staged_index={index:?}\nrestored_index={restored_index:?}"
        );
    }
}

/// An index write has to be projected through the exact diff, not through the hunks the view shows.
/// With Ignore Whitespace on, unstaging the one content hunk here must put HEAD's `three` line back
/// in the index and leave the re-indented first line, which the view hides, exactly as it was.
#[gpui::test]
async fn test_unstage_three_with_ignore_whitespace_restores_head_line(
    cx: &mut gpui::TestAppContext,
) {
    override_test_settings(cx);
    set_guardrail_mode(WhitespaceDiffMode::IgnoreWhitespace, cx);
    let head = "    one\ntwo\nthree\n";
    let index = "    one\ntwo\nTHREE\n";
    let worktree = "one\ntwo\nTHREE\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();

    let diffs = guardrail_diffs(head, index, &snapshot, cx);
    let filter = WhitespaceDiffFilter::FollowSettings;
    let hunks: Vec<_> = diffs.uncommitted.view(filter).hunks(&snapshot).collect();
    assert_eq!(
        hunks.len(),
        1,
        "only the three/THREE line is a content change; the re-indented first line is hidden"
    );
    assert_eq!(&head[hunks[0].diff_base_byte_range.clone()], "three\n");

    let (edits, _) = ready_views(&diffs.uncommitted, &diffs.unstaged, filter)
        .map(|(uncommitted, unstaged)| {
            IndexEditRequest {
                uncommitted,
                unstaged,
                hunks: &hunks,
                buffer: &snapshot,
                stage: false,
                file_exists: true,
            }
            .compute()
        })
        .expect("both diffs hold ignore_whitespace");
    let edits = edits.expect("the file exists in HEAD and in the index");
    assert_eq!(apply_guardrail_edits(index, &edits), head);
}

/// The modes compare lines rather than classify an already-computed raw hunk as one indivisible
/// unit, so a block that was re-indented and had one line's content changed shows only the changed
/// row: the re-indented rows are whitespace-equivalent context.
#[gpui::test]
async fn test_ignore_whitespace_shows_only_the_changed_row_of_a_reindented_block(
    cx: &mut gpui::TestAppContext,
) {
    override_test_settings(cx);
    set_guardrail_mode(WhitespaceDiffMode::IgnoreWhitespace, cx);
    let head = "    one\n    two\n    three\n";
    let worktree = "one\nTWO\nthree\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();

    let hunks = guardrail_visible_hunks(head, &snapshot, cx);
    let rows: Vec<Range<u32>> = hunks
        .iter()
        .map(|(range, _)| range.start.row..range.end.row)
        .collect();
    assert_eq!(rows, vec![1..2]);
}

/// A line holding a single space is not a change under the whitespace-ignoring
/// modes, matching `git diff --ignore-all-space`.
#[gpui::test]
async fn test_whitespace_only_line_is_not_a_change(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let head = " \n";
    let worktree = "\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();
    for mode in [
        WhitespaceDiffMode::TrimWhitespace,
        WhitespaceDiffMode::IgnoreWhitespace,
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
    ] {
        set_guardrail_mode(mode, cx);
        let hunks = guardrail_visible_hunks(head, &snapshot, cx);
        assert!(
            hunks.is_empty(),
            "mode {} showed a hunk for {head:?} to {worktree:?}: {hunks:?}",
            guardrail_mode_name(mode)
        );
    }
}

/// The base text is normalized to line feeds before any mode sees it, so a HEAD with CRLF endings
/// gives the same hunks as the same HEAD with LF endings. Both runs are checked against typed rows
/// and base offsets, so a mistake shared by the two line endings still fails.
#[gpui::test]
async fn test_crlf_head_gives_the_same_hunks_as_lf_in_every_mode(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    let head_lf = "one\ntwo \n\nthree\n";
    let head_crlf = "one\r\ntwo \r\n\r\nthree\r\n";
    let worktree = "one\nTWO\n\nthree\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();
    for &mode in GUARDRAIL_MODES {
        set_guardrail_mode(mode, cx);
        for head in [head_crlf, head_lf] {
            let hunks = guardrail_hunks_with_base_text(head, &snapshot, cx).await;
            let shown: Vec<(Range<u32>, Range<usize>)> = hunks
                .iter()
                .map(|(range, base)| (range.start.row..range.end.row, base.clone()))
                .collect();
            // Only the second line differs, and the base offsets are the
            // normalized ones, which is the point of the test.
            assert_eq!(
                shown,
                vec![(1..2, 4..9)],
                "mode {} on head={head:?} showed {shown:?}",
                guardrail_mode_name(mode)
            );
        }
    }
}

/// A space or a tab is formatting, so adding one beside or between non-breaking spaces hides. A
/// non-breaking space is a character a reader sees, so turning an ordinary space into one, or one
/// back into a space, is a change and must stay visible in both ignore modes, as it does under `git
/// diff -w`. The tokenizer returns both as one whitespace run, which is why the run has to be split
/// rather than kept or dropped whole. The expected counts are per mode: none, trim, ignore
/// whitespace, ignore whitespace and empty lines.
#[gpui::test]
async fn test_space_beside_a_non_breaking_space(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    for (head, worktree, expected_hunk_counts) in [
        ("a\u{a0}b\n", "a \u{a0}b\n", [1, 1, 0, 0]),
        ("a\u{a0}\u{a0}b\n", "a\u{a0} \u{a0}b\n", [1, 1, 0, 0]),
        ("a b\n", "a\u{a0}b\n", [1, 1, 1, 1]),
        ("a\u{a0}b\n", "a b\n", [1, 1, 1, 1]),
        ("foo bar\n", "foobar\n", [1, 1, 1, 1]),
    ] {
        for (mode_index, &mode) in GUARDRAIL_MODES.iter().enumerate() {
            set_guardrail_mode(mode, cx);
            let buffer = Buffer::new(
                ReplicaId::LOCAL,
                BufferId::new(1).unwrap(),
                worktree.to_string(),
            );
            let snapshot = buffer.snapshot();
            let hunks = guardrail_visible_hunks(head, &snapshot, cx);
            assert_eq!(
                hunks.len(),
                expected_hunk_counts[mode_index],
                "mode {} on head={head:?} worktree={worktree:?} showed {hunks:?}",
                guardrail_mode_name(mode)
            );
        }
    }
}

/// A space added inside repeated punctuation, such as between the two closing parentheses of
/// `foo(bar())`, is formatting like any other, so both ignore modes hide it, as `git diff -w` does.
/// The expected counts are per mode: none, trim, ignore whitespace, ignore whitespace and empty
/// lines.
#[gpui::test]
async fn test_space_inside_repeated_punctuation(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    for (head, worktree, expected_hunk_counts) in [
        ("foo(bar())\n", "foo( bar() )\n", [1, 1, 0, 0]),
        ("call(a, b)\n", "call( a, b )\n", [1, 1, 0, 0]),
        ("a == b\n", "a = b\n", [1, 1, 1, 1]),
    ] {
        for (mode_index, &mode) in GUARDRAIL_MODES.iter().enumerate() {
            set_guardrail_mode(mode, cx);
            let buffer = Buffer::new(
                ReplicaId::LOCAL,
                BufferId::new(1).unwrap(),
                worktree.to_string(),
            );
            let snapshot = buffer.snapshot();
            let hunks = guardrail_visible_hunks(head, &snapshot, cx);
            assert_eq!(
                hunks.len(),
                expected_hunk_counts[mode_index],
                "mode {} on head={head:?} worktree={worktree:?} showed {hunks:?}",
                guardrail_mode_name(mode)
            );
        }
    }
}

/// The two hunks this mode shows for a deleted first line beside a changed later line touch in the
/// buffer at offset 0, while their HEAD sides are 0..11 and 12..25, so HEAD's blank row at 11..12
/// belongs to neither hunk. Staging both has to leave that row in the index, and unstaging has to
/// give HEAD back whether the two hunks go together or one at a time, in either order.
#[gpui::test]
async fn test_touching_hunks_round_trip_in_every_stage_order(cx: &mut gpui::TestAppContext) {
    override_test_settings(cx);
    set_guardrail_mode(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines, cx);
    let head = "let a = 1;\n\nprefix(foo);\nc = 3;\n";
    let worktree = "prefix(bar);\nc = 3;\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();
    let filter = WhitespaceDiffFilter::FollowSettings;

    let visible: Vec<_> = guardrail_diffs(head, head, &snapshot, cx)
        .uncommitted
        .view(filter)
        .hunks(&snapshot)
        .map(|hunk| {
            (
                hunk.buffer_range.to_offset(&snapshot),
                hunk.diff_base_byte_range,
            )
        })
        .collect();
    assert_eq!(
        visible,
        vec![(0..0, 0..11), (0..13, 12..25)],
        "the two hunks touch in the buffer while their HEAD sides do not"
    );

    let staged = guardrail_index_after(head, head, &snapshot, true, Some(&[0, 1]), cx);
    assert_eq!(
        staged, "\nprefix(bar);\nc = 3;\n",
        "staging both hunks must keep HEAD's blank row, which belongs to neither"
    );

    let unstage_together =
        guardrail_index_after(head, &staged, &snapshot, false, Some(&[0, 1]), cx);
    let unstage_first_then_rest = guardrail_index_after(
        head,
        &guardrail_index_after(head, &staged, &snapshot, false, Some(&[0]), cx),
        &snapshot,
        false,
        Some(&[1]),
        cx,
    );
    let unstage_last_then_rest = guardrail_index_after(
        head,
        &guardrail_index_after(head, &staged, &snapshot, false, Some(&[1]), cx),
        &snapshot,
        false,
        Some(&[0]),
        cx,
    );
    assert_eq!(
        (
            unstage_together.as_str(),
            unstage_first_then_rest.as_str(),
            unstage_last_then_rest.as_str()
        ),
        (head, head, head),
        "every unstaging order must give HEAD back: together={unstage_together:?} \
         first_then_rest={unstage_first_then_rest:?} last_then_rest={unstage_last_then_rest:?}"
    );
}

/// A deleted line that a blank row follows has to come back in front of that row, not behind it.
/// Where the insertion goes is chosen by comparing HEAD's bytes on each side of the hunk against
/// the index's run of blank rows, and a run of one row is a single newline, so the comparison in
/// front of the hunk has to ask whether those bytes begin a row rather than end one. The case is
/// HEAD's second line gone from the worktree with a blank row sitting where it was, and a later
/// line changed, so two hunks are in play.
#[gpui::test]
async fn test_unstaged_line_returns_before_the_blank_row_it_precedes(
    cx: &mut gpui::TestAppContext,
) {
    override_test_settings(cx);
    set_guardrail_mode(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines, cx);
    let head = "    foo(a);\na\u{a0}b\n\nfoo(a);\n    foo(a);\n";
    let worktree = "foo(a);  \nfoo(a);\n\nfoo(b);\n    foo(a);\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();

    let staged = guardrail_index_after(head, head, &snapshot, true, None, cx);
    let unstage_together = guardrail_index_after(head, &staged, &snapshot, false, None, cx);
    let unstage_first_then_rest = guardrail_index_after(
        head,
        &guardrail_index_after(head, &staged, &snapshot, false, Some(&[0]), cx),
        &snapshot,
        false,
        Some(&[1]),
        cx,
    );
    let unstage_last_then_rest = guardrail_index_after(
        head,
        &guardrail_index_after(head, &staged, &snapshot, false, Some(&[1]), cx),
        &snapshot,
        false,
        Some(&[0]),
        cx,
    );
    assert_eq!(
        (
            unstage_together.as_str(),
            unstage_first_then_rest.as_str(),
            unstage_last_then_rest.as_str()
        ),
        (head, head, head),
        "every unstaging order must give HEAD back byte for byte\nstaged={staged:?}\n\
         together={unstage_together:?}\nfirst_then_rest={unstage_first_then_rest:?}\n\
         last_then_rest={unstage_last_then_rest:?}"
    );
}

/// An unstaged hunk that ends exactly where an uncommitted hunk starts still overlaps it for an
/// editor with no whitespace filtering. A whitespace mode walks past such a hunk instead, because
/// the mode can hide every hunk between the two.
#[gpui::test]
async fn test_unstaged_hunk_ending_at_an_uncommitted_hunk_start_overlaps_it(
    cx: &mut TestAppContext,
) {
    use settings::SettingsStore;

    cx.update(|cx| {
        let store = SettingsStore::new(cx, &settings::default_settings());
        cx.set_global(store);
    });

    // HEAD differs from the worktree on row 2 while the index differs from it
    // on row 1, so the unstaged hunk ends where the uncommitted hunk starts.
    let worktree = "a\nB\nc\nd\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();
    let head = "a\nB\nX\nd\n";
    let index = "a\nb\nc\nd\n";
    let unstaged = cx.new(|cx| BufferDiff::new_with_base_text(index, &snapshot, cx));
    let uncommitted = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(head, &snapshot, cx);
        diff.set_secondary_diff(unstaged.clone(), cx);
        diff
    });
    let uncommitted_snapshot = uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
    let hunks: Vec<_> = uncommitted_snapshot
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks(&snapshot)
        .collect();

    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].range, Point::new(2, 0)..Point::new(3, 0));
    assert_eq!(
        hunks[0].secondary_status,
        DiffHunkSecondaryStatus::OverlapsWithSecondaryHunk,
        "the unstaged hunk ends at the uncommitted hunk's start, which overlaps it"
    );

    // The same file with nothing staged, so the index equals HEAD and the
    // unstaged hunk covers exactly the uncommitted one.
    let unstaged_nothing_staged = cx.new(|cx| BufferDiff::new_with_base_text(index, &snapshot, cx));
    let uncommitted_nothing_staged = cx.new(|cx| {
        let mut diff = BufferDiff::new_with_base_text(index, &snapshot, cx);
        diff.set_secondary_diff(unstaged_nothing_staged.clone(), cx);
        diff
    });
    let nothing_staged_snapshot =
        uncommitted_nothing_staged.read_with(cx, |diff, cx| diff.snapshot(cx));
    let nothing_staged_hunks: Vec<_> = nothing_staged_snapshot
        .view(WhitespaceDiffFilter::FollowSettings)
        .hunks(&snapshot)
        .collect();

    assert_eq!(nothing_staged_hunks.len(), 1);
    assert_eq!(
        nothing_staged_hunks[0].range,
        Point::new(1, 0)..Point::new(2, 0)
    );
    assert_eq!(
        nothing_staged_hunks[0].secondary_status,
        DiffHunkSecondaryStatus::HasSecondaryHunk,
        "with nothing staged the unstaged hunk is the uncommitted hunk"
    );
}

/// Invariant I1, the other way round: in the mode that also ignores empty lines a pair of hunks can
/// touch in the base while a row the mode hides separates them in the buffer.
#[gpui::test]
async fn test_hunks_touching_in_the_base_keep_a_hidden_buffer_row_between_them(
    cx: &mut gpui::TestAppContext,
) {
    override_test_settings(cx);
    set_guardrail_mode(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines, cx);

    // "let a = 1;" is new, the blank row after it is hidden, and "prefix(foo);"
    // replaces "prefix(bar);". The first hunk adds nothing to the base, so both
    // hunks' base ranges start at offset 0.
    let head = "prefix(bar);\nc = 3;\n";
    let worktree = "let a = 1;\n\nprefix(foo);\nc = 3;\n";
    let buffer = Buffer::new(
        ReplicaId::LOCAL,
        BufferId::new(1).unwrap(),
        worktree.to_string(),
    );
    let snapshot = buffer.snapshot();

    let hunks = guardrail_visible_hunks(head, &snapshot, cx);
    assert_eq!(
        hunks,
        vec![
            (Point::new(0, 0)..Point::new(1, 0), 0..0),
            (Point::new(2, 0)..Point::new(3, 0), 0..13),
        ],
    );
    assert_eq!(hunks[0].1.end, hunks[1].1.start);
    assert_eq!(
        test_row_text(&snapshot, hunks[0].0.end.row).as_deref(),
        Some("")
    );
}
