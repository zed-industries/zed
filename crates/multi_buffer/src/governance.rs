use collections::BTreeMap;
use serde::{Deserialize, Serialize};

/// 4-state `forge verify` verdict surfaced on MultiBuffer diff files and hunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum VerifyVerdict {
    Pass,
    Fail,
    Incomplete,
    NotConfigured,
}

impl VerifyVerdict {
    pub fn badge_label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Incomplete => "INCOMPLETE",
            Self::NotConfigured => "NOT_CONFIGURED",
        }
    }
}

/// `forge lean` scope-creep footprint warning attached to a diffed file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeanWarning {
    pub out_of_spec: bool,
    pub reason: Option<String>,
    pub added_lines: usize,
    pub deleted_lines: usize,
}

impl LeanWarning {
    pub fn badge_label(&self) -> Option<&'static str> {
        if self.out_of_spec {
            Some("SCOPE CREEP")
        } else {
            None
        }
    }
}

/// Per-buffer (with optional per-hunk row overrides) governance badge metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GovernanceBadge {
    pub verify: VerifyVerdict,
    pub lean: Option<LeanWarning>,
    pub hunk_verdicts: BTreeMap<u32, VerifyVerdict>,
}

impl GovernanceBadge {
    pub fn new(verify: VerifyVerdict) -> Self {
        Self {
            verify,
            lean: None,
            hunk_verdicts: BTreeMap::new(),
        }
    }

    pub fn with_lean_warning(mut self, warning: LeanWarning) -> Self {
        self.lean = Some(warning);
        self
    }

    pub fn with_hunk_verdict(mut self, start_row: u32, verdict: VerifyVerdict) -> Self {
        self.hunk_verdicts.insert(start_row, verdict);
        self
    }

    pub fn verdict_for_row(&self, start_row: u32) -> VerifyVerdict {
        self.hunk_verdicts
            .get(&start_row)
            .copied()
            .unwrap_or(self.verify)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MultiBuffer, MultiBufferDiffHunk, MultiBufferRow};
    use buffer_diff::{DiffHunkStatus, DiffHunkStatusKind};
    use gpui::{App, AppContext as _};
    use language::Buffer;

    #[test]
    fn badge_labels_and_hunk_override_work() {
        assert_eq!(VerifyVerdict::Pass.badge_label(), "PASS");
        assert_eq!(VerifyVerdict::Fail.badge_label(), "FAIL");
        assert_eq!(VerifyVerdict::Incomplete.badge_label(), "INCOMPLETE");
        assert_eq!(VerifyVerdict::NotConfigured.badge_label(), "NOT_CONFIGURED");

        let badge = GovernanceBadge::new(VerifyVerdict::Pass)
            .with_lean_warning(LeanWarning {
                out_of_spec: true,
                reason: Some("Touched unrelated module".to_string()),
                added_lines: 18,
                deleted_lines: 4,
            })
            .with_hunk_verdict(10, VerifyVerdict::Fail);

        assert_eq!(
            badge.lean.as_ref().and_then(LeanWarning::badge_label),
            Some("SCOPE CREEP")
        );
        assert_eq!(badge.verdict_for_row(0), VerifyVerdict::Pass);
        assert_eq!(badge.verdict_for_row(10), VerifyVerdict::Fail);
    }

    #[gpui::test]
    fn multibuffer_tracks_and_clears_governance_badges(cx: &mut App) {
        let buffer = cx.new(|cx| Buffer::local("line 1\nline 2\nline 3\n", cx));
        let buffer_id = buffer.read(cx).remote_id();
        let multibuffer = cx.new(|cx| MultiBuffer::singleton(buffer.clone(), cx));

        multibuffer.update(cx, |mb, cx| {
            let badge = GovernanceBadge::new(VerifyVerdict::Incomplete)
                .with_lean_warning(LeanWarning {
                    out_of_spec: true,
                    reason: Some("Out of spec edit".to_string()),
                    added_lines: 5,
                    deleted_lines: 1,
                })
                .with_hunk_verdict(1, VerifyVerdict::Fail);
            mb.set_governance_badge(buffer_id, badge, cx);
        });

        let snapshot = multibuffer.read(cx).snapshot(cx);
        let stored = snapshot
            .governance_badge(buffer_id)
            .expect("badge present on snapshot");
        assert_eq!(stored.verify, VerifyVerdict::Incomplete);
        assert_eq!(
            stored.lean.as_ref().and_then(LeanWarning::badge_label),
            Some("SCOPE CREEP")
        );

        let synthetic_hunk = MultiBufferDiffHunk {
            row_range: MultiBufferRow(1)..MultiBufferRow(2),
            buffer_id,
            buffer_range: text::Anchor::min_for_buffer(buffer_id)
                ..text::Anchor::max_for_buffer(buffer_id),
            diff_base_byte_range: crate::BufferOffset(0)..crate::BufferOffset(0),
            status: DiffHunkStatus {
                kind: DiffHunkStatusKind::Modified,
                secondary: buffer_diff::DiffHunkSecondaryStatus::HasSecondaryHunk,
            },
            word_diffs: Vec::new(),
            excerpt_range: crate::ExcerptRange {
                context: text::Anchor::min_for_buffer(buffer_id)
                    ..text::Anchor::max_for_buffer(buffer_id),
                primary: text::Anchor::min_for_buffer(buffer_id)
                    ..text::Anchor::max_for_buffer(buffer_id),
            },
            multi_buffer_range: crate::Anchor::Min..crate::Anchor::Max,
        };
        assert_eq!(
            snapshot.hunk_verify_verdict(&synthetic_hunk),
            Some(VerifyVerdict::Fail)
        );

        multibuffer.update(cx, |mb, cx| {
            mb.clear_governance_badges(cx);
        });
        let cleared = multibuffer.read(cx).snapshot(cx);
        assert!(cleared.governance_badge(buffer_id).is_none());
    }
}
