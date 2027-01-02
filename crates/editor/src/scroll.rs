mod actions;
mod animation;
pub(crate) mod autoscroll;
pub(crate) mod scroll_amount;

use crate::editor_settings::ScrollBeyondLastLine;
use crate::{
    Anchor, DisplayPoint, DisplayRow, Editor, EditorEvent, EditorMode, EditorSettings,
    MultiBufferSnapshot, RowExt, SelectionEffects, SizingBehavior, ToPoint,
    display_map::{DisplaySnapshot, ToDisplayPoint},
    hover_popover::hide_hover,
    persistence::EditorDb,
};
use animation::{ScrollAnimation, ScrollViewportExtent};
pub use animation::{ScrollAnimationKind, ScrollBehavior};
pub use autoscroll::{Autoscroll, AutoscrollStrategy};
use core::fmt::Debug;
use gpui::{
    Along, App, AppContext as _, Axis, Context, Entity, EntityId, OngoingScroll, Pixels, Task,
    TouchPhase, Window, point,
};
use language::language_settings::{AllLanguageSettings, SoftWrap};
use language::{Bias, Point};
pub use scroll_amount::ScrollAmount;
use settings::Settings;
use std::{
    cmp::Ordering,
    time::{Duration, Instant},
};
use ui::scrollbars::ScrollbarAutoHide;
use util::ResultExt;
use workspace::{ItemId, WorkspaceId};

const SCROLLBAR_SHOW_INTERVAL: Duration = Duration::from_secs(1);

pub(crate) fn should_smooth_scroll(cx: &App) -> bool {
    EditorSettings::get_global(cx).smooth_scrolling.enabled && !cx.reduce_motion()
}

pub struct WasScrolled(pub(crate) bool);

pub type ScrollOffset = f64;
pub type ScrollPixelOffset = f64;
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollAnchor {
    pub offset: gpui::Point<ScrollOffset>,
    pub anchor: Anchor,
}

impl ScrollAnchor {
    pub(super) fn new() -> Self {
        Self {
            offset: gpui::Point::default(),
            anchor: Anchor::Min,
        }
    }

    pub fn scroll_position(&self, snapshot: &DisplaySnapshot) -> gpui::Point<ScrollOffset> {
        self.offset.apply_along(Axis::Vertical, |offset| {
            if self.anchor == Anchor::Min {
                0.
            } else {
                let scroll_top = self.anchor.to_display_point(snapshot).row().as_f64();
                (offset + scroll_top).max(0.)
            }
        })
    }

    pub fn top_row(&self, buffer: &MultiBufferSnapshot) -> u32 {
        self.anchor.to_point(buffer).row
    }
}

/// In the split diff view, the two sides share a ScrollAnchor using this struct.
/// Either side can set a ScrollAnchor that points to its own multibuffer, and we store the ID of the display map
/// that the last-written anchor came from so that we know how to resolve it to a DisplayPoint.
///
/// For normal editors, this just acts as a wrapper around a ScrollAnchor.
#[derive(Clone, Copy, Debug)]
pub struct SharedScrollAnchor {
    pub scroll_anchor: ScrollAnchor,
    pub display_map_id: Option<EntityId>,
    pub(crate) animation: ScrollAnimation,
}

impl SharedScrollAnchor {
    pub fn scroll_position(&self, snapshot: &DisplaySnapshot) -> gpui::Point<ScrollOffset> {
        let snapshot = if let Some(display_map_id) = self.display_map_id
            && display_map_id != snapshot.display_map_id
        {
            let companion_snapshot = snapshot
                .companion_snapshot()
                .expect("shared scroll anchor references a non native display map, but snapshot has no companion");
            assert_eq!(
                companion_snapshot.display_map_id, display_map_id,
                "shared scroll anchor display map should match the snapshot's split companion"
            );
            companion_snapshot
        } else {
            snapshot
        };

        self.scroll_anchor.scroll_position(snapshot)
    }

    pub fn scroll_top_display_point(&self, snapshot: &DisplaySnapshot) -> DisplayPoint {
        let snapshot = if let Some(display_map_id) = self.display_map_id
            && display_map_id != snapshot.display_map_id
        {
            let companion_snapshot = snapshot
                .companion_snapshot()
                .expect("shared scroll anchor references a non native display map, but snapshot has no companion");
            assert_eq!(
                companion_snapshot.display_map_id, display_map_id,
                "shared scroll anchor display map should match the snapshot's split companion"
            );
            companion_snapshot
        } else {
            snapshot
        };

        self.scroll_anchor.anchor.to_display_point(snapshot)
    }
}

#[derive(Copy, Clone, Default, PartialEq, Eq)]
pub enum ScrollbarThumbState {
    #[default]
    Idle,
    Hovered,
    Dragging,
}

#[derive(PartialEq, Eq)]
pub struct ActiveScrollbarState {
    axis: Axis,
    thumb_state: ScrollbarThumbState,
}

impl ActiveScrollbarState {
    pub fn new(axis: Axis, thumb_state: ScrollbarThumbState) -> Self {
        ActiveScrollbarState { axis, thumb_state }
    }

    pub fn thumb_state_for_axis(&self, axis: Axis) -> Option<ScrollbarThumbState> {
        (self.axis == axis).then_some(self.thumb_state)
    }
}

pub(crate) struct ScrollManager {
    pub(crate) vertical_scroll_margin: ScrollOffset,
    anchor: Entity<SharedScrollAnchor>,
    /// Value to be used for clamping the x component of the SharedScrollAnchor's offset.
    ///
    /// We store this outside the SharedScrollAnchor so that the two sides of a split diff can share
    /// a horizontal scroll offset that may be out of range for one of the editors (when one side is wider than the other).
    /// Each side separately clamps the x component using its own scroll_max_x when reading from the SharedScrollAnchor.
    scroll_max_x: Option<f64>,
    ongoing: OngoingScroll,
    /// The second element indicates whether the autoscroll request is local
    /// (true) or remote (false). Local requests are initiated by user actions,
    /// while remote requests come from external sources.
    autoscroll_request: Option<(Autoscroll, bool)>,
    pending_horizontal_autoscroll: Option<(Autoscroll, bool)>,
    last_autoscroll: Option<(
        gpui::Point<ScrollOffset>,
        ScrollOffset,
        ScrollOffset,
        AutoscrollStrategy,
    )>,
    show_scrollbars: bool,
    hide_scrollbar_task: Option<Task<()>>,
    active_scrollbar: Option<ActiveScrollbarState>,
    visible_line_count: Option<f64>,
    visible_column_count: Option<f64>,
    forbid_vertical_scroll: bool,
    minimap_thumb_state: Option<ScrollbarThumbState>,
    _save_scroll_position_task: Task<()>,
}

impl ScrollManager {
    pub fn new(cx: &mut Context<Editor>) -> Self {
        let anchor = cx.new(|_| SharedScrollAnchor {
            scroll_anchor: ScrollAnchor::new(),
            display_map_id: None,
            animation: ScrollAnimation::new(),
        });
        ScrollManager {
            vertical_scroll_margin: EditorSettings::get_global(cx).vertical_scroll_margin,
            anchor,
            scroll_max_x: None,
            ongoing: OngoingScroll::default(),
            autoscroll_request: None,
            pending_horizontal_autoscroll: None,
            show_scrollbars: true,
            hide_scrollbar_task: None,
            active_scrollbar: None,
            last_autoscroll: None,
            visible_line_count: None,
            visible_column_count: None,
            forbid_vertical_scroll: false,
            minimap_thumb_state: None,
            _save_scroll_position_task: Task::ready(()),
        }
    }

    pub fn clone_state(
        &mut self,
        other: &Self,
        other_snapshot: &DisplaySnapshot,
        my_snapshot: &DisplaySnapshot,
        cx: &mut Context<Editor>,
    ) {
        let native_anchor = other.native_anchor(other_snapshot, cx);
        self.anchor.update(cx, |this, _| {
            this.scroll_anchor = native_anchor;
            this.display_map_id = Some(my_snapshot.display_map_id);
            this.animation.cancel();
        });
        self.ongoing = other.ongoing;
    }

    pub fn offset(&self, cx: &App) -> gpui::Point<f64> {
        let mut offset = self.anchor.read(cx).scroll_anchor.offset;
        if let Some(max_x) = self.scroll_max_x {
            offset.x = offset.x.min(max_x);
        }
        offset
    }

    /// Get a ScrollAnchor whose `anchor` field is guaranteed to point into the multibuffer for the provided snapshot.
    ///
    /// For normal editors, this just retrieves the internal ScrollAnchor and is lossless. When the editor is part of a split diff,
    /// we may need to translate the anchor to point to the "native" multibuffer first. That translation is lossy,
    /// so this method should be used sparingly---if you just need a scroll position or display point, call the appropriate helper method instead,
    /// since they can losslessly handle the case where the ScrollAnchor was last set from the other side.
    pub fn native_anchor(&self, snapshot: &DisplaySnapshot, cx: &App) -> ScrollAnchor {
        let shared = self.anchor.read(cx);

        let mut result = if let Some(display_map_id) = shared.display_map_id
            && display_map_id != snapshot.display_map_id
        {
            let companion_snapshot = snapshot
                .companion_snapshot()
                .expect("shared scroll anchor references a non native display map, but the snapshot has no companion");
            assert_eq!(
                companion_snapshot.display_map_id, display_map_id,
                "shared scroll anchor display map should match the companion used for native anchor conversion"
            );

            let mut display_point = shared
                .scroll_anchor
                .anchor
                .to_display_point(companion_snapshot);
            *display_point.column_mut() = 0;
            let buffer_point = snapshot.display_point_to_point(display_point, Bias::Left);
            let anchor = snapshot.buffer_snapshot().anchor_before(buffer_point);
            ScrollAnchor {
                anchor,
                offset: shared.scroll_anchor.offset,
            }
        } else {
            shared.scroll_anchor
        };

        if let Some(max_x) = self.scroll_max_x {
            result.offset.x = result.offset.x.min(max_x);
        }
        result
    }

    pub fn shared_scroll_anchor(&self, cx: &App) -> SharedScrollAnchor {
        let mut shared = *self.anchor.read(cx);
        if let Some(max_x) = self.scroll_max_x {
            shared.scroll_anchor.offset.x = shared.scroll_anchor.offset.x.min(max_x);
        }
        shared
    }

    pub fn scroll_top_display_point(&self, snapshot: &DisplaySnapshot, cx: &App) -> DisplayPoint {
        self.anchor.read(cx).scroll_top_display_point(snapshot)
    }

    pub fn scroll_anchor_entity(&self) -> Entity<SharedScrollAnchor> {
        self.anchor.clone()
    }

    pub fn set_shared_scroll_anchor(&mut self, entity: Entity<SharedScrollAnchor>) {
        self.anchor = entity;
    }

    pub fn unshare_scroll_anchor(&mut self, snapshot: &DisplaySnapshot, cx: &mut Context<Editor>) {
        let scroll_anchor = self.native_anchor(snapshot, cx);
        self.anchor = cx.new(|_| SharedScrollAnchor {
            scroll_anchor,
            display_map_id: Some(snapshot.display_map_id),
            animation: ScrollAnimation::new(),
        });
    }

    pub fn filter_scroll_delta(
        &mut self,
        delta: &mut gpui::Point<Pixels>,
        touch_phase: TouchPhase,
    ) {
        self.ongoing.filter(delta, touch_phase);
    }

    pub fn scroll_position(
        &self,
        snapshot: &DisplaySnapshot,
        cx: &App,
    ) -> gpui::Point<ScrollOffset> {
        let mut pos = self.anchor.read(cx).scroll_position(snapshot);
        if let Some(max_x) = self.scroll_max_x {
            pos.x = pos.x.min(max_x);
        }
        pos
    }

    fn viewport_extent(&self) -> ScrollViewportExtent {
        ScrollViewportExtent::new(self.visible_column_count, self.visible_line_count)
    }

    fn clamp_visual_position(
        &self,
        mut position: gpui::Point<ScrollOffset>,
    ) -> gpui::Point<ScrollOffset> {
        position.x = position.x.max(0.0);
        position.y = position.y.max(0.0);
        if let Some(max_x) = self.scroll_max_x {
            position.x = position.x.min(max_x);
        }
        position
    }

    pub(crate) fn has_active_animation(&self, cx: &App) -> bool {
        self.anchor.read(cx).animation.is_active()
    }

    pub(crate) fn cancel_animation(&mut self, cx: &mut Context<Editor>) {
        if self.anchor.read(cx).animation.is_active() {
            self.anchor.update(cx, |shared, _| {
                shared.animation.cancel();
            });
        }
    }

    pub(crate) fn take_visual_scroll_position_and_cancel(
        &mut self,
        snapshot: &DisplaySnapshot,
        now: Instant,
        cx: &mut Context<Editor>,
    ) -> Option<gpui::Point<ScrollOffset>> {
        let animation = self.anchor.read(cx).animation;
        if !animation.is_active() {
            return None;
        }
        if !animation.is_active_at(now) {
            self.cancel_animation(cx);
            return None;
        }
        let logical = self.scroll_position(snapshot, cx);
        let offset = self
            .anchor
            .update(cx, |shared, _| shared.animation.take_offset_and_cancel(now));
        cx.notify();
        Some(self.clamp_visual_position(logical + offset))
    }

    pub(crate) fn visual_scroll_position(
        &self,
        logical_position: gpui::Point<ScrollOffset>,
        cx: &App,
    ) -> gpui::Point<ScrollOffset> {
        if !should_smooth_scroll(cx) {
            return logical_position;
        }
        let animation = self.anchor.read(cx).animation;
        if !animation.is_active() {
            return logical_position;
        }
        let offset = animation.current_offset(cx.background_executor().now());
        point(
            (logical_position.x + offset.x).max(0.0),
            (logical_position.y + offset.y).max(0.0),
        )
    }

    pub(crate) fn sample_visual_scroll_position(
        &mut self,
        logical_position: gpui::Point<ScrollOffset>,
        cx: &mut Context<Editor>,
    ) -> (gpui::Point<ScrollOffset>, bool) {
        if !should_smooth_scroll(cx) {
            self.cancel_animation(cx);
            return (logical_position, false);
        }
        if !self.anchor.read(cx).animation.is_active() {
            return (logical_position, false);
        }
        let now = cx.background_executor().now();
        let sample = self
            .anchor
            .update(cx, |shared, _| shared.animation.sample(now));
        let visual = point(
            (logical_position.x + sample.offset.x).max(0.0),
            (logical_position.y + sample.offset.y).max(0.0),
        );
        (visual, sample.is_active)
    }

    fn set_scroll_position(
        &mut self,
        scroll_position: gpui::Point<ScrollOffset>,
        map: &DisplaySnapshot,
        scroll_beyond_last_line: ScrollBeyondLastLine,
        local: bool,
        autoscroll: bool,
        behavior: ScrollBehavior,
        workspace_id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> WasScrolled {
        let scroll_top = scroll_position.y.max(0.);
        let scroll_top = match scroll_beyond_last_line {
            ScrollBeyondLastLine::OnePage => scroll_top,
            ScrollBeyondLastLine::Off => {
                if let Some(height_in_lines) = self.visible_line_count {
                    let max_row = map.max_point().row().as_f64();
                    scroll_top.min(max_row - height_in_lines + 1.).max(0.)
                } else {
                    scroll_top
                }
            }
            ScrollBeyondLastLine::VerticalScrollMargin => {
                if let Some(height_in_lines) = self.visible_line_count {
                    let max_row = map.max_point().row().as_f64();
                    scroll_top
                        .min(max_row - height_in_lines + 1. + self.vertical_scroll_margin)
                        .max(0.)
                } else {
                    scroll_top
                }
            }
        };
        let scroll_top_row = DisplayRow(scroll_top as u32);
        let scroll_top_buffer_point = map
            .clip_point(
                DisplayPoint::new(scroll_top_row, scroll_position.x as u32),
                Bias::Left,
            )
            .to_point(map);
        let top_anchor = map.buffer_snapshot().anchor_before(scroll_top_buffer_point);

        self.set_anchor(
            ScrollAnchor {
                anchor: top_anchor,
                offset: point(
                    scroll_position.x.max(0.),
                    scroll_top - top_anchor.to_display_point(map).row().as_f64(),
                ),
            },
            map,
            scroll_top_buffer_point.row,
            local,
            autoscroll,
            behavior,
            workspace_id,
            window,
            cx,
        )
    }

    fn set_anchor(
        &mut self,
        anchor: ScrollAnchor,
        display_map: &DisplaySnapshot,
        top_row: u32,
        local: bool,
        autoscroll: bool,
        behavior: ScrollBehavior,
        workspace_id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> WasScrolled {
        let adjusted_anchor = if self.forbid_vertical_scroll {
            let current = self.anchor.read(cx);
            ScrollAnchor {
                offset: gpui::Point::new(anchor.offset.x, current.scroll_anchor.offset.y),
                anchor: current.scroll_anchor.anchor,
            }
        } else {
            anchor
        };

        let old_scroll_max_x = self.scroll_max_x.take();
        self.autoscroll_request.take();
        if !autoscroll {
            self.pending_horizontal_autoscroll.take();
        }

        let current = *self.anchor.read(cx);
        let animation_kind = behavior
            .animation_kind()
            .filter(|_| should_smooth_scroll(cx));

        if current.scroll_anchor == adjusted_anchor {
            if animation_kind.is_none() && current.animation.is_active() {
                self.cancel_animation(cx);
                cx.notify();
            }
            return WasScrolled(false);
        }

        let animation_update = animation_kind.map(|kind| {
            let mut old_position = current.scroll_position(display_map);
            if let Some(max_x) = old_scroll_max_x {
                old_position.x = old_position.x.min(max_x);
            }
            let new_position = adjusted_anchor.scroll_position(display_map);
            let target_delta = new_position - old_position;
            let now = cx.background_executor().now();
            let viewport = self.viewport_extent();
            (target_delta, kind, viewport, now)
        });

        self.anchor.update(cx, |shared, _| {
            shared.scroll_anchor = adjusted_anchor;
            shared.display_map_id = Some(display_map.display_map_id);
            if let Some((target_delta, kind, viewport, now)) = animation_update {
                shared
                    .animation
                    .animate_delta(target_delta, kind, viewport, now);
            } else if shared.animation.is_active() {
                shared.animation.cancel();
            }
        });
        cx.emit(EditorEvent::ScrollPositionChanged { local, autoscroll });
        self.show_scrollbars(window, cx);
        if let Some(workspace_id) = workspace_id {
            let item_id = cx.entity().entity_id().as_u64() as ItemId;
            let executor = cx.background_executor().clone();

            let db = EditorDb::global(cx);
            self._save_scroll_position_task = cx.background_executor().spawn(async move {
                executor.timer(Duration::from_millis(10)).await;
                log::debug!(
                    "Saving scroll position for item {item_id:?} in workspace {workspace_id:?}"
                );
                db.save_scroll_position(
                    item_id,
                    workspace_id,
                    top_row,
                    anchor.offset.x,
                    anchor.offset.y,
                )
                .await
                .log_err();
            });
        }
        cx.notify();

        WasScrolled(true)
    }

    pub fn show_scrollbars(&mut self, window: &mut Window, cx: &mut Context<Editor>) {
        if !self.show_scrollbars {
            self.show_scrollbars = true;
            cx.notify();
        }

        if cx.default_global::<ScrollbarAutoHide>().should_hide() {
            self.hide_scrollbar_task = Some(cx.spawn_in(window, async move |editor, cx| {
                cx.background_executor()
                    .timer(SCROLLBAR_SHOW_INTERVAL)
                    .await;
                editor
                    .update(cx, |editor, cx| {
                        editor.scroll_manager.show_scrollbars = false;
                        cx.notify();
                    })
                    .log_err();
            }));
        } else {
            self.hide_scrollbar_task = None;
        }
    }

    pub fn scrollbars_visible(&self) -> bool {
        self.show_scrollbars
    }

    pub fn has_autoscroll_request(&self) -> bool {
        self.autoscroll_request.is_some()
    }

    pub fn take_autoscroll_request(&mut self) -> Option<(Autoscroll, bool)> {
        self.autoscroll_request.take()
    }

    pub(crate) fn take_pending_horizontal_autoscroll(&mut self) -> Option<(Autoscroll, bool)> {
        self.pending_horizontal_autoscroll.take()
    }

    pub(crate) fn set_pending_horizontal_autoscroll(
        &mut self,
        request: Option<(Autoscroll, bool)>,
    ) {
        self.pending_horizontal_autoscroll = request;
    }

    pub fn active_scrollbar_state(&self) -> Option<&ActiveScrollbarState> {
        self.active_scrollbar.as_ref()
    }

    pub fn dragging_scrollbar_axis(&self) -> Option<Axis> {
        self.active_scrollbar
            .as_ref()
            .filter(|scrollbar| scrollbar.thumb_state == ScrollbarThumbState::Dragging)
            .map(|scrollbar| scrollbar.axis)
    }

    pub fn any_scrollbar_dragged(&self) -> bool {
        self.active_scrollbar
            .as_ref()
            .is_some_and(|scrollbar| scrollbar.thumb_state == ScrollbarThumbState::Dragging)
    }

    pub fn set_hovered_scroll_thumb_axis(&mut self, axis: Axis, cx: &mut Context<Editor>) {
        self.update_active_scrollbar_state(
            Some(ActiveScrollbarState::new(
                axis,
                ScrollbarThumbState::Hovered,
            )),
            cx,
        );
    }

    pub fn set_dragged_scroll_thumb_axis(&mut self, axis: Axis, cx: &mut Context<Editor>) {
        self.update_active_scrollbar_state(
            Some(ActiveScrollbarState::new(
                axis,
                ScrollbarThumbState::Dragging,
            )),
            cx,
        );
    }

    pub fn reset_scrollbar_state(&mut self, cx: &mut Context<Editor>) {
        self.update_active_scrollbar_state(None, cx);
    }

    fn update_active_scrollbar_state(
        &mut self,
        new_state: Option<ActiveScrollbarState>,
        cx: &mut Context<Editor>,
    ) {
        if self.active_scrollbar != new_state {
            self.active_scrollbar = new_state;
            cx.notify();
        }
    }

    pub fn set_is_hovering_minimap_thumb(&mut self, hovered: bool, cx: &mut Context<Editor>) {
        self.update_minimap_thumb_state(
            Some(if hovered {
                ScrollbarThumbState::Hovered
            } else {
                ScrollbarThumbState::Idle
            }),
            cx,
        );
    }

    pub fn set_is_dragging_minimap(&mut self, cx: &mut Context<Editor>) {
        self.update_minimap_thumb_state(Some(ScrollbarThumbState::Dragging), cx);
    }

    pub fn hide_minimap_thumb(&mut self, cx: &mut Context<Editor>) {
        self.update_minimap_thumb_state(None, cx);
    }

    pub fn is_dragging_minimap(&self) -> bool {
        self.minimap_thumb_state
            .is_some_and(|state| state == ScrollbarThumbState::Dragging)
    }

    fn update_minimap_thumb_state(
        &mut self,
        thumb_state: Option<ScrollbarThumbState>,
        cx: &mut Context<Editor>,
    ) {
        if self.minimap_thumb_state != thumb_state {
            self.minimap_thumb_state = thumb_state;
            cx.notify();
        }
    }

    pub fn minimap_thumb_state(&self) -> Option<ScrollbarThumbState> {
        self.minimap_thumb_state
    }

    pub fn clamp_scroll_left(&mut self, max: f64, cx: &mut Context<Editor>) -> bool {
        let current_x = self.anchor.read(cx).scroll_anchor.offset.x;
        self.scroll_max_x = Some(max);
        if current_x > max {
            if self.anchor.read(cx).animation.is_active() {
                self.anchor.update(cx, |shared, _| {
                    shared.animation.cancel_axis(Axis::Horizontal);
                });
            }
            true
        } else {
            false
        }
    }

    pub fn set_forbid_vertical_scroll(&mut self, forbid: bool) {
        self.forbid_vertical_scroll = forbid;
    }

    pub fn forbid_vertical_scroll(&self) -> bool {
        self.forbid_vertical_scroll
    }
}

impl Editor {
    pub fn has_autoscroll_request(&self) -> bool {
        self.scroll_manager.has_autoscroll_request()
    }

    pub fn set_forbid_vertical_scroll(&mut self, forbid: bool) {
        self.scroll_manager.set_forbid_vertical_scroll(forbid);
    }

    pub fn scroll_top_display_point(&self, snapshot: &DisplaySnapshot, cx: &App) -> DisplayPoint {
        self.scroll_manager.scroll_top_display_point(snapshot, cx)
    }

    pub fn vertical_scroll_margin(&self) -> usize {
        self.scroll_manager.vertical_scroll_margin as usize
    }

    pub(crate) fn scroll_beyond_last_line(&self, cx: &App) -> ScrollBeyondLastLine {
        match self.mode {
            EditorMode::Minimap { .. }
            | EditorMode::Full {
                sizing_behavior: SizingBehavior::Default,
                ..
            } => EditorSettings::get_global(cx).scroll_beyond_last_line,

            EditorMode::Full { .. } | EditorMode::SingleLine | EditorMode::AutoHeight { .. } => {
                ScrollBeyondLastLine::Off
            }
        }
    }

    pub fn set_vertical_scroll_margin(&mut self, margin_rows: usize, cx: &mut Context<Self>) {
        self.scroll_manager.vertical_scroll_margin = margin_rows as f64;
        cx.notify();
    }

    pub fn visible_line_count(&self) -> Option<f64> {
        self.scroll_manager.visible_line_count
    }

    pub fn visible_row_count(&self) -> Option<u32> {
        self.visible_line_count()
            .map(|line_count| line_count as u32 - 1)
    }

    pub fn visible_column_count(&self) -> Option<f64> {
        self.scroll_manager.visible_column_count
    }

    pub(crate) fn set_visible_line_count(
        &mut self,
        lines: f64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let opened_first_time = self.scroll_manager.visible_line_count.is_none();
        self.scroll_manager.visible_line_count = Some(lines);
        if opened_first_time {
            self.update_data_on_scroll(false, window, cx);
        }
    }

    pub(crate) fn set_visible_column_count(&mut self, columns: f64) {
        self.scroll_manager.visible_column_count = Some(columns);
    }

    pub fn scroll_anchor(&self, cx: &App) -> ScrollAnchor {
        self.scroll_manager.shared_scroll_anchor(cx).scroll_anchor
    }

    pub(crate) fn take_visual_scroll_position_and_cancel_animation(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Point<ScrollOffset>> {
        if !self.scroll_manager.has_active_animation(cx) {
            return None;
        }
        let display_map = self.display_map.update(cx, |map, cx| map.snapshot(cx));
        let now = cx.background_executor().now();
        self.scroll_manager
            .take_visual_scroll_position_and_cancel(&display_map, now, cx)
    }

    pub fn apply_scroll_delta(
        &mut self,
        scroll_delta: gpui::Point<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut delta = scroll_delta;
        if self.scroll_manager.forbid_vertical_scroll {
            delta.y = 0.0;
        }
        let display_map = self.display_map.update(cx, |map, cx| map.snapshot(cx));
        let position = self.scroll_manager.scroll_position(&display_map, cx) + delta.map(f64::from);
        self.set_scroll_position_taking_display_map(
            position,
            true,
            false,
            ScrollBehavior::instant(),
            display_map,
            window,
            cx,
        );
    }

    pub fn set_scroll_position(
        &mut self,
        scroll_position: gpui::Point<ScrollOffset>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> WasScrolled {
        self.set_scroll_position_with_behavior(
            scroll_position,
            ScrollBehavior::instant(),
            window,
            cx,
        )
    }

    pub fn set_scroll_position_with_behavior(
        &mut self,
        scroll_position: gpui::Point<ScrollOffset>,
        behavior: ScrollBehavior,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> WasScrolled {
        let mut position = scroll_position;
        if self.scroll_manager.forbid_vertical_scroll {
            let current_position = self.scroll_position(cx);
            position.y = current_position.y;
        }
        self.set_scroll_position_internal(position, true, false, behavior, window, cx)
    }

    /// Scrolls so that `row` is at the top of the editor view.
    pub fn set_scroll_top_row(
        &mut self,
        row: DisplayRow,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        self.set_scroll_top_row_with_behavior(row, ScrollBehavior::instant(), window, cx);
    }

    pub(crate) fn set_scroll_top_row_with_behavior(
        &mut self,
        row: DisplayRow,
        behavior: ScrollBehavior,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        let snapshot = self.snapshot(window, cx).display_snapshot;
        let new_screen_top = DisplayPoint::new(row, 0);
        let new_screen_top = new_screen_top.to_offset(&snapshot, Bias::Left);
        let new_anchor = snapshot.buffer_snapshot().anchor_before(new_screen_top);

        self.set_scroll_anchor_with_behavior(
            ScrollAnchor {
                anchor: new_anchor,
                offset: Default::default(),
            },
            behavior,
            window,
            cx,
        );
    }

    pub(crate) fn set_scroll_position_internal(
        &mut self,
        scroll_position: gpui::Point<ScrollOffset>,
        local: bool,
        autoscroll: bool,
        behavior: ScrollBehavior,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> WasScrolled {
        let map = self.display_map.update(cx, |map, cx| map.snapshot(cx));
        self.set_scroll_position_taking_display_map(
            scroll_position,
            local,
            autoscroll,
            behavior,
            map,
            window,
            cx,
        )
    }

    fn effective_scroll_behavior(&self, behavior: ScrollBehavior) -> ScrollBehavior {
        if matches!(self.mode, EditorMode::Minimap { .. }) {
            ScrollBehavior::instant()
        } else {
            behavior
        }
    }

    fn set_scroll_position_taking_display_map(
        &mut self,
        scroll_position: gpui::Point<ScrollOffset>,
        local: bool,
        autoscroll: bool,
        behavior: ScrollBehavior,
        display_map: DisplaySnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> WasScrolled {
        hide_hover(self, cx);
        let workspace_id = self.workspace.as_ref().and_then(|workspace| workspace.1);

        self.edit_prediction_preview
            .set_previous_scroll_position(None);

        let adjusted_position = if self.scroll_manager.forbid_vertical_scroll {
            let current_position = self.scroll_manager.scroll_position(&display_map, cx);
            gpui::Point::new(scroll_position.x, current_position.y)
        } else {
            scroll_position
        };
        let scroll_beyond_last_line = self.scroll_beyond_last_line(cx);
        let behavior = self.effective_scroll_behavior(behavior);
        self.scroll_manager.set_scroll_position(
            adjusted_position,
            &display_map,
            scroll_beyond_last_line,
            local,
            autoscroll,
            behavior,
            workspace_id,
            window,
            cx,
        )
    }

    pub fn scroll_position(&self, cx: &mut Context<Self>) -> gpui::Point<ScrollOffset> {
        let display_map = self.display_map.update(cx, |map, cx| map.snapshot(cx));
        self.scroll_manager.scroll_position(&display_map, cx)
    }

    pub fn set_scroll_anchor(
        &mut self,
        scroll_anchor: ScrollAnchor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_scroll_anchor_with_behavior(scroll_anchor, ScrollBehavior::instant(), window, cx);
    }

    fn set_scroll_anchor_with_behavior(
        &mut self,
        scroll_anchor: ScrollAnchor,
        behavior: ScrollBehavior,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        hide_hover(self, cx);
        let workspace_id = self.workspace.as_ref().and_then(|workspace| workspace.1);
        let display_map = self.display_map.update(cx, |map, cx| map.snapshot(cx));
        let top_row = scroll_anchor
            .anchor
            .to_point(&self.buffer().read(cx).snapshot(cx))
            .row;
        let behavior = self.effective_scroll_behavior(behavior);
        self.scroll_manager.set_anchor(
            scroll_anchor,
            &display_map,
            top_row,
            true,
            false,
            behavior,
            workspace_id,
            window,
            cx,
        );
    }

    pub(crate) fn set_scroll_anchor_remote(
        &mut self,
        scroll_anchor: ScrollAnchor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        hide_hover(self, cx);
        let workspace_id = self.workspace.as_ref().and_then(|workspace| workspace.1);
        let buffer_snapshot = self.buffer().read(cx).snapshot(cx);
        if !scroll_anchor.anchor.is_valid(&buffer_snapshot) {
            log::warn!("Invalid scroll anchor: {:?}", scroll_anchor);
            return;
        }
        let display_map = self.display_map.update(cx, |map, cx| map.snapshot(cx));
        let top_row = scroll_anchor.anchor.to_point(&buffer_snapshot).row;
        self.scroll_manager.set_anchor(
            scroll_anchor,
            &display_map,
            top_row,
            false,
            false,
            ScrollBehavior::instant(),
            workspace_id,
            window,
            cx,
        );
    }

    pub fn scroll_screen(
        &mut self,
        amount: &ScrollAmount,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.mode, EditorMode::SingleLine) {
            cx.propagate();
            return;
        }

        if self.take_rename(true, window, cx).is_some() {
            return;
        }

        let mut current_position = self.scroll_position(cx);
        let Some(visible_line_count) = self.visible_line_count() else {
            return;
        };
        let Some(mut visible_column_count) = self.visible_column_count() else {
            return;
        };

        // If the user has a preferred line length, and has the editor
        // configured to wrap at the preferred line length, or bounded to it,
        // use that value over the visible column count. This was mostly done so
        // that tests could actually be written for vim's `z l`, `z h`, `z
        // shift-l` and `z shift-h` commands, as there wasn't a good way to
        // configure the editor to only display a certain number of columns. If
        // that ever happens, this could probably be removed.
        let settings = AllLanguageSettings::get_global(cx);
        if matches!(settings.defaults.soft_wrap, SoftWrap::Bounded)
            && (settings.defaults.preferred_line_length as f64) < visible_column_count
        {
            visible_column_count = settings.defaults.preferred_line_length as f64;
        }

        // If the scroll position is currently at the left edge of the document
        // (x == 0.0) and the intent is to scroll right, the gutter's margin
        // should first be added to the current position, otherwise the cursor
        // will end at the column position minus the margin, which looks off.
        if current_position.x == 0.0
            && amount.columns(visible_column_count) > 0.
            && let Some(last_position_map) = &self.last_position_map
        {
            current_position.x +=
                f64::from(self.gutter_dimensions.margin / last_position_map.em_advance);
        }
        let new_position = current_position
            + point(
                amount.columns(visible_column_count),
                amount.lines(visible_line_count),
            );
        self.set_scroll_position_with_behavior(
            new_position,
            ScrollBehavior::keyboard(),
            window,
            cx,
        );
    }

    pub fn scroll_screen_with_cursor_margin(
        &mut self,
        amount: &ScrollAmount,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.scroll_screen(amount, window, cx);

        let Some(visible_line_count) = self.visible_line_count() else {
            return;
        };
        let display_snapshot = self.display_map.update(cx, |map, cx| map.snapshot(cx));
        let top = self
            .scroll_manager
            .scroll_top_display_point(&display_snapshot, cx);
        let vertical_scroll_margin =
            (self.vertical_scroll_margin() as u32).min(visible_line_count as u32 / 2);

        let max_point = display_snapshot.max_point();
        let min_row = if top.row().0 == 0 {
            DisplayRow(0)
        } else {
            DisplayRow(top.row().0 + vertical_scroll_margin)
        };
        let max_row = if top.row().0 + visible_line_count as u32 >= max_point.row().0 {
            max_point.row()
        } else {
            DisplayRow(
                (top.row().0 + visible_line_count as u32)
                    .saturating_sub(1 + vertical_scroll_margin),
            )
        };

        self.change_selections(
            SelectionEffects::no_scroll().nav_history(false),
            window,
            cx,
            |s| {
                s.move_with(&mut |map, selection| {
                    let head = selection.head();
                    let new_row = if head.row() < min_row {
                        min_row
                    } else if head.row() > max_row {
                        max_row
                    } else {
                        head.row()
                    };
                    if new_row != head.row() {
                        let new_head =
                            map.clip_point(DisplayPoint::new(new_row, head.column()), Bias::Left);
                        selection.collapse_to(new_head, selection.goal);
                    }
                })
            },
        );
    }

    /// Returns an ordering. The newest selection is:
    ///     Ordering::Equal => on screen
    ///     Ordering::Less => above or to the left of the screen
    ///     Ordering::Greater => below or to the right of the screen
    pub fn newest_selection_on_screen(&self, window: &mut Window, cx: &mut App) -> Ordering {
        let snapshot = self.display_map.update(cx, |map, cx| map.snapshot(cx));
        let newest_head = self
            .selections
            .newest_anchor()
            .head()
            .to_display_point(&snapshot);
        let screen_top = self.scroll_manager.scroll_top_display_point(&snapshot, cx);

        if screen_top > newest_head {
            return Ordering::Less;
        }

        if let (Some(visible_lines), Some(visible_columns)) =
            (self.visible_line_count(), self.visible_column_count())
            && newest_head.row() <= DisplayRow(screen_top.row().0 + visible_lines as u32)
        {
            let text_layout_details = self.text_layout_details(window, cx);
            let font_id = text_layout_details
                .text_system
                .resolve_font(&text_layout_details.editor_style.text.font());
            let font_size = text_layout_details
                .editor_style
                .text
                .font_size
                .to_pixels(text_layout_details.rem_size);
            let on_screen = match text_layout_details
                .text_system
                .em_advance(font_id, font_size)
                .log_err()
            {
                Some(em_advance) => {
                    let head_x = snapshot.x_for_display_point(newest_head, &text_layout_details);
                    let screen_left_x =
                        snapshot.x_for_display_point(screen_top, &text_layout_details);
                    head_x <= screen_left_x + em_advance * visible_columns as f32
                }
                None => newest_head.column() <= screen_top.column() + visible_columns as u32,
            };
            if on_screen {
                return Ordering::Equal;
            }
        }

        Ordering::Greater
    }

    pub fn read_scroll_position_from_db(
        &mut self,
        item_id: u64,
        workspace_id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        let scroll_position = EditorDb::global(cx).get_scroll_position(item_id, workspace_id);
        if let Ok(Some((top_row, x, y))) = scroll_position {
            let top_anchor = self
                .buffer()
                .read(cx)
                .snapshot(cx)
                .anchor_before(Point::new(top_row, 0));
            let scroll_anchor = ScrollAnchor {
                offset: gpui::Point::new(x, y),
                anchor: top_anchor,
            };
            self.set_scroll_anchor(scroll_anchor, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_tests::{init_test, update_test_editor_settings};
    use crate::test::editor_test_context::EditorTestContext;
    use crate::{CursorShape, MovePageDown, ScrollCursorCenter};
    use gpui::{
        BorrowAppContext as _, ScrollDelta, ScrollEvent, TestAppContext, UpdateGlobal as _,
        VisualContext as _, px, size,
    };
    use settings::SettingsStore;

    async fn setup_smooth_scroll_editor(
        cx: &mut TestAppContext,
        smooth_enabled: bool,
        line_count: usize,
    ) -> (EditorTestContext, Pixels) {
        init_test(cx, |_| {});
        update_test_editor_settings(cx, &move |settings| {
            settings.smooth_scrolling.get_or_insert_default().enabled = Some(smooth_enabled);
        });
        let mut editor_cx = EditorTestContext::new(cx).await;
        let line_height = editor_cx.update_editor(|editor, window, cx| {
            editor
                .style(cx)
                .text
                .line_height_in_pixels(window.rem_size())
        });
        let window = editor_cx.window;
        editor_cx.simulate_window_resize(window, size(px(800.0), 10.0 * line_height));

        let content = (0..line_count)
            .map(|row| format!("line {row:03} {}", "x".repeat(140)))
            .collect::<Vec<_>>()
            .join("\n");
        editor_cx.set_state(&format!("ˇ{content}"));
        draw_frame(&mut editor_cx);
        (editor_cx, line_height)
    }

    fn draw_frame(cx: &mut EditorTestContext) {
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
    }

    fn visual_scroll_position(cx: &mut EditorTestContext) -> gpui::Point<ScrollOffset> {
        cx.update_editor(|editor, _, _| {
            editor
                .last_position_map
                .as_ref()
                .expect("editor should have painted at least once")
                .scroll_position
        })
    }

    fn logical_scroll_position(cx: &mut EditorTestContext) -> gpui::Point<ScrollOffset> {
        cx.update_editor(|editor, _, cx| editor.scroll_position(cx))
    }

    fn has_active_scroll_animation(cx: &mut EditorTestContext) -> bool {
        cx.update_editor(|editor, _, cx| editor.scroll_manager.has_active_animation(cx))
    }

    fn editor_center(cx: &mut EditorTestContext) -> gpui::Point<Pixels> {
        cx.update_editor(|editor, _, _| {
            editor
                .last_position_map
                .as_ref()
                .expect("editor should have painted at least once")
                .text_hitbox
                .bounds
                .center()
        })
    }

    fn set_smooth_scrolling_enabled(cx: &mut EditorTestContext, enabled: bool) {
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .editor
                        .smooth_scrolling
                        .get_or_insert_default()
                        .enabled = Some(enabled);
                });
            });
        });
    }

    #[gpui::test]
    async fn test_smooth_scroll_disabled_zero_interference(cx: &mut TestAppContext) {
        let (mut cx, _line_height) = setup_smooth_scroll_editor(cx, false, 80).await;
        let center = editor_center(&mut cx);

        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Lines(point(0.0, -3.0)),
            ..Default::default()
        });
        draw_frame(&mut cx);

        assert!(!has_active_scroll_animation(&mut cx));
        assert_eq!(logical_scroll_position(&mut cx).y, 3.0);
        assert_eq!(visual_scroll_position(&mut cx).y, 3.0);

        cx.update_editor(|editor, window, cx| {
            editor.scroll_screen(&ScrollAmount::Page(1.0), window, cx);
        });
        draw_frame(&mut cx);

        assert!(!has_active_scroll_animation(&mut cx));
        assert_eq!(
            visual_scroll_position(&mut cx).y,
            logical_scroll_position(&mut cx).y
        );
    }

    #[gpui::test]
    async fn test_smooth_scroll_mouse_wheel_lines_and_keyboard_curves(cx: &mut TestAppContext) {
        let (mut cx, _line_height) = setup_smooth_scroll_editor(cx, true, 120).await;
        let center = editor_center(&mut cx);

        // Mouse wheel ScrollDelta::Lines uses CSS ease with distance-scaled duration
        // (~148ms for 4 lines), starting gently instead of jumping most of the scroll on frame 1.
        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Lines(point(0.0, -4.0)),
            ..Default::default()
        });
        assert!(has_active_scroll_animation(&mut cx));
        assert_eq!(logical_scroll_position(&mut cx).y, 4.0);

        draw_frame(&mut cx);
        let at_start = visual_scroll_position(&mut cx).y;
        assert!(at_start < 0.1, "expected start near 0, got {at_start}");

        cx.executor().advance_clock(Duration::from_millis(16));
        draw_frame(&mut cx);
        let at_16ms = visual_scroll_position(&mut cx).y;
        assert!(
            at_16ms > at_start && at_16ms < 1.2,
            "first 60fps frame should start gently (<30% of 4 lines), got {at_16ms}"
        );

        cx.executor().advance_clock(Duration::from_millis(34));
        draw_frame(&mut cx);
        let at_50ms = visual_scroll_position(&mut cx).y;

        assert!(at_50ms > at_16ms && at_50ms < 4.0);
        // CSS ease at 50ms of 148ms (~u=0.338) covers ~58% (~2.33 lines), allowing pixel snapping.
        assert!(
            (at_50ms - 2.33).abs() < 0.25,
            "expected ~2.33 at 50ms, got {at_50ms}"
        );
        assert!(has_active_scroll_animation(&mut cx));

        cx.executor().advance_clock(Duration::from_millis(105));
        draw_frame(&mut cx);
        assert!(!has_active_scroll_animation(&mut cx));
        assert_eq!(visual_scroll_position(&mut cx).y, 4.0);

        // Keyboard MovePageDown / autoscroll animates over distance-scaled duration (155..220ms).
        // Place cursor at row 8 so MovePageDown moves it past the visible viewport (rows 4..14).
        cx.update_editor(|editor, window, cx| {
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([Point::new(8, 0)..Point::new(8, 0)]);
            });
            editor.move_page_down(
                &MovePageDown {
                    center_cursor: false,
                },
                window,
                cx,
            );
        });
        draw_frame(&mut cx);
        let target_after_page_down = logical_scroll_position(&mut cx).y;
        assert!(target_after_page_down > 4.0);
        assert!(has_active_scroll_animation(&mut cx));
        let visual_after_page_down_start = visual_scroll_position(&mut cx).y;
        assert!(visual_after_page_down_start < target_after_page_down);

        // Still animating at 100ms because keyboard duration is >= 155ms.
        cx.executor().advance_clock(Duration::from_millis(100));
        draw_frame(&mut cx);
        assert!(has_active_scroll_animation(&mut cx));
        let visual_at_100ms = visual_scroll_position(&mut cx).y;
        assert!(visual_at_100ms > visual_after_page_down_start);
        assert!(visual_at_100ms < target_after_page_down);

        cx.executor().advance_clock(Duration::from_millis(130));
        draw_frame(&mut cx);
        assert!(!has_active_scroll_animation(&mut cx));
        assert!(
            (visual_scroll_position(&mut cx).y - target_after_page_down).abs() < 0.1,
            "expected arrival at {target_after_page_down}, got {}",
            visual_scroll_position(&mut cx).y
        );
    }

    #[gpui::test]
    async fn test_smooth_scroll_direction_change_mid_animation(cx: &mut TestAppContext) {
        let (mut cx, _line_height) = setup_smooth_scroll_editor(cx, true, 120).await;
        let center = editor_center(&mut cx);

        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Lines(point(0.0, -12.0)),
            ..Default::default()
        });
        draw_frame(&mut cx);

        cx.executor().advance_clock(Duration::from_millis(80));
        draw_frame(&mut cx);
        let visual_before_reversal = visual_scroll_position(&mut cx).y;
        assert!(visual_before_reversal > 2.0 && visual_before_reversal < 12.0);

        // Reverse direction back toward row 2 while scrolling down.
        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Lines(point(0.0, 10.0)),
            ..Default::default()
        });
        assert_eq!(logical_scroll_position(&mut cx).y, 2.0);
        draw_frame(&mut cx);
        let visual_at_reversal = visual_scroll_position(&mut cx).y;
        assert!(
            (visual_at_reversal - visual_before_reversal).abs() < 0.15,
            "reversing direction should not jump: {visual_before_reversal} -> {visual_at_reversal}"
        );

        cx.executor().advance_clock(Duration::from_millis(80));
        draw_frame(&mut cx);
        let visual_mid_reversal = visual_scroll_position(&mut cx).y;
        assert!(visual_mid_reversal < visual_at_reversal);

        cx.executor().advance_clock(Duration::from_millis(200));
        draw_frame(&mut cx);
        assert!(!has_active_scroll_animation(&mut cx));
        assert_eq!(visual_scroll_position(&mut cx).y, 2.0);
    }

    #[gpui::test]
    async fn test_smooth_scroll_instant_jump_and_pixel_handoff_zero_jump(cx: &mut TestAppContext) {
        let (mut cx, line_height) = setup_smooth_scroll_editor(cx, true, 120).await;
        let center = editor_center(&mut cx);

        // Start a mouse-wheel animation to row 15.
        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Lines(point(0.0, -15.0)),
            ..Default::default()
        });
        draw_frame(&mut cx);
        cx.executor().advance_clock(Duration::from_millis(40));
        draw_frame(&mut cx);

        let visual_before_pixels = visual_scroll_position(&mut cx).y;
        assert!(visual_before_pixels > 1.0 && visual_before_pixels < 14.0);
        assert!(has_active_scroll_animation(&mut cx));

        // Interrupt mid-animation with trackpad ScrollDelta::Pixels (+1 line down).
        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Pixels(point(px(0.0), -line_height)),
            ..Default::default()
        });
        draw_frame(&mut cx);

        assert!(!has_active_scroll_animation(&mut cx));
        let expected_after_pixels = visual_before_pixels + 1.0;
        let logical_after_pixels = logical_scroll_position(&mut cx).y;
        let visual_after_pixels = visual_scroll_position(&mut cx).y;
        assert!(
            (logical_after_pixels - expected_after_pixels).abs() < 0.15,
            "pixel handoff should anchor from visual {visual_before_pixels} + 1.0, got logical {logical_after_pixels}"
        );
        assert!(
            (visual_after_pixels - expected_after_pixels).abs() < 0.15,
            "pixel handoff should render without jump: expected {expected_after_pixels}, got {visual_after_pixels}"
        );

        // Now start a keyboard animation and interrupt with an instant scroll (e.g., scrollbar jump).
        cx.update_editor(|editor, window, cx| {
            editor.scroll_screen(&ScrollAmount::Page(1.0), window, cx);
        });
        draw_frame(&mut cx);
        assert!(has_active_scroll_animation(&mut cx));

        cx.update_editor(|editor, window, cx| {
            editor.set_scroll_position(point(0.0, 30.0), window, cx);
        });
        draw_frame(&mut cx);
        assert!(!has_active_scroll_animation(&mut cx));
        assert_eq!(logical_scroll_position(&mut cx).y, 30.0);
        assert_eq!(visual_scroll_position(&mut cx).y, 30.0);
    }

    #[gpui::test]
    async fn test_smooth_scroll_rapid_wheel_and_keyboard_accumulate_target(
        cx: &mut TestAppContext,
    ) {
        let (mut cx, _line_height) = setup_smooth_scroll_editor(cx, true, 120).await;
        let center = editor_center(&mut cx);

        // Rapid wheel notches across frames must accumulate onto logical target, never losing clicks.
        for _ in 0..4 {
            cx.simulate_event(ScrollEvent {
                position: center,
                delta: ScrollDelta::Lines(point(0.0, -3.0)),
                ..Default::default()
            });
            draw_frame(&mut cx);
            cx.executor().advance_clock(Duration::from_millis(20));
        }

        assert_eq!(logical_scroll_position(&mut cx).y, 12.0);
        let visual_mid = visual_scroll_position(&mut cx).y;
        assert!(visual_mid > 0.0 && visual_mid < 12.0);
        assert!(has_active_scroll_animation(&mut cx));

        cx.executor().advance_clock(Duration::from_millis(270));
        draw_frame(&mut cx);
        assert!(!has_active_scroll_animation(&mut cx));
        assert_eq!(visual_scroll_position(&mut cx).y, 12.0);

        // Rapid keyboard scroll_screen calls accumulate and settle cleanly.
        cx.update_editor(|editor, window, cx| {
            editor.scroll_screen(&ScrollAmount::Line(5.0), window, cx);
        });
        draw_frame(&mut cx);
        cx.executor().advance_clock(Duration::from_millis(30));
        draw_frame(&mut cx);
        let visual_before_second = visual_scroll_position(&mut cx).y;

        cx.update_editor(|editor, window, cx| {
            editor.scroll_screen(&ScrollAmount::Line(5.0), window, cx);
        });
        draw_frame(&mut cx);
        assert_eq!(logical_scroll_position(&mut cx).y, 22.0);
        assert!(
            (visual_scroll_position(&mut cx).y - visual_before_second).abs() < 0.15,
            "retargeting should preserve visual position"
        );

        cx.executor().advance_clock(Duration::from_millis(310));
        draw_frame(&mut cx);
        assert!(!has_active_scroll_animation(&mut cx));
        assert_eq!(visual_scroll_position(&mut cx).y, 22.0);
    }

    #[gpui::test]
    async fn test_smooth_scroll_back_to_back_after_settling(cx: &mut TestAppContext) {
        let (mut cx, _line_height) = setup_smooth_scroll_editor(cx, true, 120).await;
        let center = editor_center(&mut cx);

        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Lines(point(0.0, -5.0)),
            ..Default::default()
        });
        draw_frame(&mut cx);
        cx.executor().advance_clock(Duration::from_millis(230));
        draw_frame(&mut cx);
        assert!(!has_active_scroll_animation(&mut cx));
        assert_eq!(visual_scroll_position(&mut cx).y, 5.0);

        // Wait while idle, then trigger another animated scroll.
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Lines(point(0.0, -5.0)),
            ..Default::default()
        });
        assert_eq!(logical_scroll_position(&mut cx).y, 10.0);
        draw_frame(&mut cx);
        assert!(has_active_scroll_animation(&mut cx));
        assert!(
            (visual_scroll_position(&mut cx).y - 5.0).abs() < 0.1,
            "second animation should start cleanly from settled position 5.0"
        );

        cx.executor().advance_clock(Duration::from_millis(230));
        draw_frame(&mut cx);
        assert!(!has_active_scroll_animation(&mut cx));
        assert_eq!(visual_scroll_position(&mut cx).y, 10.0);
    }

    #[gpui::test]
    async fn test_smooth_scroll_settings_and_reduce_motion_terminate_mid_animation(
        cx: &mut TestAppContext,
    ) {
        let (mut cx, _line_height) = setup_smooth_scroll_editor(cx, true, 120).await;
        let center = editor_center(&mut cx);

        // Disable smooth_scrolling mid-animation.
        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Lines(point(0.0, -10.0)),
            ..Default::default()
        });
        draw_frame(&mut cx);
        cx.executor().advance_clock(Duration::from_millis(25));
        draw_frame(&mut cx);
        assert!(has_active_scroll_animation(&mut cx));
        assert!(visual_scroll_position(&mut cx).y < 10.0);

        set_smooth_scrolling_enabled(&mut cx, false);
        draw_frame(&mut cx);
        assert!(!has_active_scroll_animation(&mut cx));
        assert_eq!(visual_scroll_position(&mut cx).y, 10.0);

        // Re-enable smooth_scrolling, start another animation, then enable reduce_motion mid-flight.
        set_smooth_scrolling_enabled(&mut cx, true);
        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Lines(point(0.0, -10.0)),
            ..Default::default()
        });
        draw_frame(&mut cx);
        cx.executor().advance_clock(Duration::from_millis(25));
        draw_frame(&mut cx);
        assert!(has_active_scroll_animation(&mut cx));
        assert!(visual_scroll_position(&mut cx).y < 20.0);

        cx.update(|_, cx| cx.set_reduce_motion(true));
        draw_frame(&mut cx);
        assert!(!has_active_scroll_animation(&mut cx));
        assert_eq!(visual_scroll_position(&mut cx).y, 20.0);
    }

    #[gpui::test]
    async fn test_smooth_scroll_horizontal(cx: &mut TestAppContext) {
        let (mut cx, _line_height) = setup_smooth_scroll_editor(cx, true, 120).await;

        cx.update_editor(|editor, window, cx| {
            editor.scroll_screen(&ScrollAmount::Column(10.0), window, cx);
        });
        draw_frame(&mut cx);
        let logical_x = logical_scroll_position(&mut cx).x;
        assert!(logical_x >= 10.0);
        assert!(has_active_scroll_animation(&mut cx));
        let visual_x_start = visual_scroll_position(&mut cx).x;
        assert!(visual_x_start < logical_x);

        cx.executor().advance_clock(Duration::from_millis(50));
        draw_frame(&mut cx);
        let visual_x_mid = visual_scroll_position(&mut cx).x;
        assert!(visual_x_mid > visual_x_start && visual_x_mid < logical_x);

        cx.executor().advance_clock(Duration::from_millis(210));
        draw_frame(&mut cx);
        assert!(!has_active_scroll_animation(&mut cx));
        assert!((visual_scroll_position(&mut cx).x - logical_x).abs() < 0.15);
    }

    #[gpui::test]
    async fn test_smooth_scroll_split_diff_sync(cx: &mut TestAppContext) {
        use crate::SplittableEditor;
        use crate::editor_settings::DiffViewStyle;
        use buffer_diff::BufferDiff;
        use fs::FakeFs;
        use language::{Buffer, Capability};
        use multi_buffer::PathKey;
        use project::Project;
        use std::sync::Arc;
        use workspace::MultiWorkspace;

        cx.update(|cx| {
            assets::Assets.load_test_fonts(cx);
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Split);
                    settings
                        .editor
                        .smooth_scrolling
                        .get_or_insert_default()
                        .enabled = Some(true);
                });
            });
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            crate::init(cx);
        });
        let fake_fs = FakeFs::new(cx.executor());
        let project = Project::test(fake_fs as Arc<dyn fs::Fs>, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let rhs_multibuffer = cx.new(|cx| {
            let mut multibuffer = crate::MultiBuffer::new(Capability::ReadWrite);
            multibuffer.set_all_diff_hunks_expanded(cx);
            multibuffer
        });
        let split_editor = cx.new_window_entity(|window, cx| {
            SplittableEditor::new(
                DiffViewStyle::Split,
                rhs_multibuffer.clone(),
                project.clone(),
                workspace,
                window,
                cx,
            )
        });

        let content = (0..120)
            .map(|row| format!("split diff line {row:03}"))
            .collect::<Vec<_>>()
            .join("\n");
        let buffer = cx.new(|cx| Buffer::local(content.clone(), cx));
        let diff = cx.new(|cx| {
            BufferDiff::new_with_base_text(&content, &buffer.read(cx).text_snapshot(), cx)
        });
        split_editor.update(cx, |editor, cx| {
            editor.update_excerpts_for_path(
                PathKey::sorted(0),
                buffer.clone(),
                vec![Point::new(0, 0)..buffer.read(cx).max_point()],
                0,
                diff.clone(),
                cx,
            );
        });
        cx.run_until_parked();

        let (rhs_editor, lhs_editor) = split_editor.read_with(cx, |editor, _| {
            (
                editor.rhs_editor().clone(),
                editor
                    .lhs_editor()
                    .expect("split editor should have lhs editor")
                    .clone(),
            )
        });

        rhs_editor.update_in(cx, |editor, window, cx| {
            editor.set_visible_line_count(20.0, window, cx);
            editor.set_visible_column_count(80.0);
            editor.scroll_screen(&ScrollAmount::Line(12.0), window, cx);
        });

        cx.executor().advance_clock(Duration::from_millis(45));

        let (rhs_visual, rhs_active) = rhs_editor.update(cx, |editor, cx| {
            let logical = editor.scroll_position(cx);
            editor
                .scroll_manager
                .sample_visual_scroll_position(logical, cx)
        });
        let (lhs_visual, lhs_active) = lhs_editor.update(cx, |editor, cx| {
            let logical = editor.scroll_position(cx);
            editor
                .scroll_manager
                .sample_visual_scroll_position(logical, cx)
        });
        let header_visual = rhs_editor.update_in(cx, |editor, window, cx| {
            let logical = editor.snapshot(window, cx).scroll_position();
            editor.scroll_manager.visual_scroll_position(logical, cx)
        });

        assert!(rhs_active);
        assert!(lhs_active);
        assert!(rhs_visual.y > 0.0 && rhs_visual.y < 12.0);
        assert_eq!(rhs_visual.y, lhs_visual.y);
        assert_eq!(header_visual.y, rhs_visual.y);

        cx.executor().advance_clock(Duration::from_millis(210));

        let (rhs_settled, rhs_still_active) = rhs_editor.update(cx, |editor, cx| {
            let logical = editor.scroll_position(cx);
            editor
                .scroll_manager
                .sample_visual_scroll_position(logical, cx)
        });
        let (lhs_settled, lhs_still_active) = lhs_editor.update(cx, |editor, cx| {
            let logical = editor.scroll_position(cx);
            editor
                .scroll_manager
                .sample_visual_scroll_position(logical, cx)
        });
        let header_settled = rhs_editor.update_in(cx, |editor, window, cx| {
            let logical = editor.snapshot(window, cx).scroll_position();
            editor.scroll_manager.visual_scroll_position(logical, cx)
        });

        assert!(!rhs_still_active);
        assert!(!lhs_still_active);
        assert_eq!(rhs_settled.y, 12.0);
        assert_eq!(lhs_settled.y, 12.0);
        assert_eq!(header_settled.y, 12.0);
    }

    #[gpui::test]
    async fn test_smooth_scroll_sticky_headers_follow_visual_scroll_position(
        cx: &mut TestAppContext,
    ) {
        use crate::element::EditorElement;

        let (mut cx, _line_height) = setup_smooth_scroll_editor(cx, true, 60).await;

        // Smooth scroll from row 0 down to row 15 (past row 5 where the outline starts).
        cx.update_editor(|editor, window, cx| {
            editor.scroll_screen(&ScrollAmount::Line(15.0), window, cx);
        });
        cx.run_until_parked();

        // Populate a synthetic outline spanning rows 5..40 after the ScrollPositionChanged
        // refresh completes on the plain-text test buffer.
        cx.update_editor(|editor, _, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let item_range =
                snapshot.anchor_before(Point::new(5, 0))..snapshot.anchor_after(Point::new(40, 0));
            let header_range =
                snapshot.anchor_before(Point::new(5, 0))..snapshot.anchor_after(Point::new(5, 10));
            editor.sticky_headers = Some(vec![language::OutlineItem {
                depth: 0,
                range: item_range,
                selection_range: header_range.clone(),
                source_range_for_text: header_range,
                text: "fn example()".into(),
                highlight_ranges: Vec::new(),
                name_ranges: Vec::new(),
                body_range: None,
                annotation_range: None,
            }]);
        });
        draw_frame(&mut cx);

        // At t=0ms visual scroll is still at row 0 (above row 5), while logical target is 15.
        // Sticky headers at visual scroll must be empty, whereas at logical scroll they include row 5.
        let (visual_headers_at_start, logical_headers) = cx.update_editor(|editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            let visual_y = editor
                .last_position_map
                .as_ref()
                .expect("editor should have painted")
                .scroll_position
                .y;
            (
                EditorElement::sticky_headers_at(editor, &snapshot, visual_y),
                EditorElement::sticky_headers(editor, &snapshot),
            )
        });
        assert!(visual_headers_at_start.is_empty());
        assert_eq!(logical_headers.len(), 1);
        assert_eq!(logical_headers[0].start_point.row, 5);

        // Once animation settles at row 15, sticky headers at visual scroll show row 5.
        cx.executor().advance_clock(Duration::from_millis(270));
        draw_frame(&mut cx);
        let visual_headers_settled = cx.update_editor(|editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            let visual_y = editor
                .last_position_map
                .as_ref()
                .expect("editor should have painted")
                .scroll_position
                .y;
            EditorElement::sticky_headers_at(editor, &snapshot, visual_y)
        });
        assert_eq!(visual_headers_settled.len(), 1);
        assert_eq!(visual_headers_settled[0].start_point.row, 5);
    }

    #[gpui::test]
    async fn test_smooth_scroll_vim_style_commands_and_cursor_animation(cx: &mut TestAppContext) {
        let (mut cx, _line_height) = setup_smooth_scroll_editor(cx, true, 120).await;
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .editor
                        .cursor_animation
                        .get_or_insert_default()
                        .enabled = Some(true);
                });
            });
        });
        cx.update_editor(|editor, _, cx| {
            editor.set_cursor_shape(CursorShape::Block, cx);
        });
        draw_frame(&mut cx);

        // Simulate Vim Ctrl-D sequence: read old_top -> scroll_screen(half page) -> read top immediately.
        let (old_top, new_top) = cx.update_editor(|editor, window, cx| {
            let snapshot = editor.display_snapshot(cx);
            let old_top = editor.scroll_top_display_point(&snapshot, cx);
            editor.scroll_screen(&ScrollAmount::Page(0.5), window, cx);
            let snapshot = editor.display_snapshot(cx);
            let new_top = editor.scroll_top_display_point(&snapshot, cx);
            (old_top, new_top)
        });
        assert!(
            new_top.row().0 >= old_top.row().0 + 4,
            "logical scroll_top_display_point must advance immediately for Vim: {old_top:?} -> {new_top:?}"
        );
        assert!(has_active_scroll_animation(&mut cx));

        draw_frame(&mut cx);
        assert!(visual_scroll_position(&mut cx).y < new_top.row().as_f64());

        cx.executor().advance_clock(Duration::from_millis(310));
        draw_frame(&mut cx);
        assert!(!has_active_scroll_animation(&mut cx));
        assert!((visual_scroll_position(&mut cx).y - new_top.row().as_f64()).abs() < 0.2);

        // Move cursor to row 60 and invoke ScrollCursorCenter (`zz`), verifying smooth scroll + cursor animation coexist cleanly.
        cx.update_editor(|editor, window, cx| {
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([Point::new(60, 0)..Point::new(60, 0)]);
            });
            editor.scroll_cursor_center(&ScrollCursorCenter, window, cx);
        });
        let target_zz = logical_scroll_position(&mut cx).y;
        assert!(target_zz >= 50.0);
        assert!(has_active_scroll_animation(&mut cx));

        draw_frame(&mut cx);
        assert!(visual_scroll_position(&mut cx).y < target_zz);

        cx.executor().advance_clock(Duration::from_millis(310));
        draw_frame(&mut cx);
        assert!(!has_active_scroll_animation(&mut cx));
        assert!((visual_scroll_position(&mut cx).y - target_zz).abs() < 0.2);
    }
}
