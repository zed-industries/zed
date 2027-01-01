use std::{cell::RefCell, rc::Rc};

use collections::HashMap;
use gpui::{Bounds, ListOffset, ListState, Point, point};
use nbformat::v4::CellId;
use ui::{Pixels, ScrollableHandle, px};

/// Scrolls the notebook by cells rather than pixels, as the height of a cell is unknown until
/// it's laid out, and laying out every cell is too slow for large notebooks.
#[derive(Clone)]
pub struct NotebookScrollHandle {
    cell_list: ListState,
    state: Rc<RefCell<ScrollHandleState>>,
}

#[derive(Default)]
struct ScrollHandleState {
    heights: HashMap<CellId, Pixels>,
    total_height: Pixels,
    /// Cells hidden above and below the viewport, including fractions of partially visible ones.
    cells_above: f32,
    cells_below: f32,
    drag: Option<Drag>,
}

/// Keeps the thumb under the cursor while cells of different heights scroll by.
struct Drag {
    max_offset: Pixels,
    offset: Pixels,
}

impl NotebookScrollHandle {
    pub fn new(cell_list: ListState) -> Self {
        Self {
            cell_list,
            state: Rc::default(),
        }
    }

    /// Must be called after the cell list is laid out. Only visits the visible cells.
    pub fn update(&self, cell_order: &[CellId]) {
        let state = &mut *self.state.borrow_mut();
        let viewport = self.cell_list.viewport_bounds();
        let first_visible = self.cell_list.logical_scroll_top().item_ix;
        state.cells_above = first_visible as f32;
        state.cells_below = 0.;

        for (index, cell_id) in cell_order.iter().enumerate().skip(first_visible) {
            let Some(cell) = self.cell_list.bounds_for_item(index) else {
                break;
            };
            if cell.top() >= viewport.bottom() {
                break;
            }
            let height = cell.size.height;
            let previous_height = state.heights.insert(cell_id.clone(), height);
            state.total_height += height - previous_height.unwrap_or_default();

            let hidden_fraction = |hidden: Pixels| hidden.max(px(0.)) / height.max(px(1.));
            if index == first_visible {
                state.cells_above += hidden_fraction(viewport.top() - cell.top());
            }
            state.cells_below = (cell_order.len() - index - 1) as f32
                + hidden_fraction(cell.bottom() - viewport.bottom());
        }
    }

    pub fn forget_heights(&self) {
        let mut state = self.state.borrow_mut();
        state.heights.clear();
        state.total_height = px(0.);
    }
}

impl ScrollableHandle for NotebookScrollHandle {
    fn max_offset(&self) -> Point<Pixels> {
        let state = self.state.borrow();
        let max_offset = if let Some(drag) = &state.drag {
            drag.max_offset
        } else if state.heights.is_empty() || state.cells_above + state.cells_below == 0. {
            px(0.)
        } else {
            let average_height = state.total_height / state.heights.len() as f32;
            let content_height = average_height * self.cell_list.item_count() as f32;
            (content_height - self.viewport().size.height).max(px(0.))
        };
        point(px(0.), max_offset)
    }

    fn offset(&self) -> Point<Pixels> {
        let max_offset = self.max_offset().y;
        let state = self.state.borrow();
        let hidden_cells = state.cells_above + state.cells_below;
        let offset = if let Some(drag) = &state.drag {
            drag.offset
        } else if hidden_cells == 0. {
            px(0.)
        } else {
            -max_offset * (state.cells_above / hidden_cells)
        };
        point(px(0.), offset)
    }

    fn set_offset(&self, point: Point<Pixels>) {
        let max_offset = self.max_offset().y;
        if max_offset == px(0.) {
            return;
        }
        let previous_offset = self.offset().y;
        let offset = point.y.clamp(-max_offset, px(0.));
        if offset == previous_offset {
            return;
        }

        let state = &mut *self.state.borrow_mut();
        if let Some(drag) = &mut state.drag {
            drag.offset = offset;
        }

        // The number of hidden cells depends on how many fit into the viewport, so move relative
        // to the current position to always follow the cursor and to reach both ends.
        let hidden_cells = state.cells_above + state.cells_below;
        let mut distance_in_last_cell = None;
        if offset < previous_offset {
            let progress = (previous_offset - offset) / (previous_offset + max_offset);
            if state.cells_below < 1. {
                distance_in_last_cell = self
                    .cell_list
                    .bounds_for_item(self.cell_list.item_count().saturating_sub(1))
                    .map(|cell| (cell.bottom() - self.viewport().bottom()) * progress);
            }
            state.cells_above += state.cells_below * progress;
        } else {
            state.cells_above *= offset / previous_offset;
        }
        state.cells_below = hidden_cells - state.cells_above;

        if -offset >= max_offset - px(1.) {
            self.cell_list.scroll_to_end();
            return;
        }
        // The cells at the top can be much shorter than the last one, so scrolling by a fraction
        // of them would leave most of it for the very end.
        if let Some(distance) = distance_in_last_cell {
            self.cell_list.scroll_by(distance.max(px(0.)));
            return;
        }

        let item_ix = state.cells_above as usize;
        self.cell_list.scroll_to(ListOffset {
            item_ix,
            offset_in_item: px(0.),
        });
        // Bounds are only available for cells below the scroll top. Cells that haven't been laid
        // out have none, so start at their top.
        if let Some(cell) = self.cell_list.bounds_for_item(item_ix) {
            self.cell_list.scroll_to(ListOffset {
                item_ix,
                offset_in_item: cell.size.height * state.cells_above.fract(),
            });
        }
    }

    fn viewport(&self) -> Bounds<Pixels> {
        self.cell_list.viewport_bounds()
    }

    fn drag_started(&self) {
        let drag = Drag {
            max_offset: self.max_offset().y,
            offset: self.offset().y,
        };
        self.state.borrow_mut().drag = Some(drag);
    }

    fn drag_ended(&self) {
        self.state.borrow_mut().drag = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        AppContext as _, Context, IntoElement, ListAlignment, ParentElement as _, Render,
        Styled as _, TestAppContext, VisualTestContext, Window, div, list, size,
    };

    const VIEWPORT_HEIGHT: f32 = 1080.;

    struct TestList {
        cell_list: ListState,
        cell_height: fn(usize) -> f32,
    }

    impl Render for TestList {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let cell_height = self.cell_height;
            div().size_full().child(
                list(self.cell_list.clone(), move |index, _, _| {
                    div().w_full().h(px(cell_height(index))).into_any_element()
                })
                .size_full(),
            )
        }
    }

    struct Notebook<'a> {
        cell_list: ListState,
        cell_order: Vec<CellId>,
        cell_height: fn(usize) -> f32,
        handle: NotebookScrollHandle,
        cx: &'a mut VisualTestContext,
    }

    impl<'a> Notebook<'a> {
        fn new(
            cell_count: usize,
            cell_height: fn(usize) -> f32,
            cx: &'a mut TestAppContext,
        ) -> Self {
            let cell_list = ListState::new(cell_count, ListAlignment::Top, px(1000.));
            let mut this = Self {
                handle: NotebookScrollHandle::new(cell_list.clone()),
                cell_order: (0..cell_count)
                    .map(|index| CellId::new(&format!("cell-{index}")).expect("valid ID"))
                    .collect(),
                cell_list,
                cell_height,
                cx: cx.add_empty_window(),
            };
            this.draw();
            this
        }

        fn draw(&mut self) {
            let view = self.cx.new(|_| TestList {
                cell_list: self.cell_list.clone(),
                cell_height: self.cell_height,
            });
            self.cx.draw(
                Point::default(),
                size(px(400.), px(VIEWPORT_HEIGHT)),
                |_, _| view.into_any_element(),
            );
            self.handle.update(&self.cell_order);
        }

        fn scroll_to_progress(&mut self, progress: f32) {
            let max_offset = self.handle.max_offset().y;
            self.handle
                .set_offset(point(px(0.), -max_offset * progress));
            self.draw();
        }
    }

    #[gpui::test]
    fn test_uniform_cells(cx: &mut TestAppContext) {
        let mut notebook = Notebook::new(80, |_| 128., cx);
        assert_eq!(notebook.handle.max_offset().y, px(80. * 128. - 1080.));
        assert_eq!(notebook.handle.offset().y, px(0.));

        // The first scroll reaches the top of the cell, as it hasn't been laid out yet.
        notebook.scroll_to_progress(0.5);
        assert_eq!(
            notebook.cell_list.logical_scroll_top(),
            ListOffset {
                item_ix: 35,
                offset_in_item: px(0.),
            }
        );
        notebook.scroll_to_progress(0.5);
        assert_eq!(notebook.cell_list.logical_scroll_top().item_ix, 35);
        assert_eq!(
            notebook.handle.offset().y,
            -notebook.handle.max_offset().y / 2.
        );
    }

    #[gpui::test]
    fn test_reaches_both_ends_with_uneven_cells(cx: &mut TestAppContext) {
        let mut notebook = Notebook::new(60, |index| if index == 58 { 5000. } else { 70. }, cx);

        notebook.scroll_to_progress(1.);
        let last_cell = notebook.cell_list.bounds_for_item(59);
        assert_eq!(
            last_cell.map(|cell| cell.bottom()),
            Some(px(VIEWPORT_HEIGHT))
        );
        assert_eq!(notebook.handle.offset(), -notebook.handle.max_offset());

        notebook.scroll_to_progress(0.);
        assert_eq!(
            notebook.cell_list.logical_scroll_top(),
            ListOffset::default()
        );
        assert_eq!(notebook.handle.offset().y, px(0.));
    }

    #[gpui::test]
    fn test_nothing_to_scroll_when_all_cells_fit(cx: &mut TestAppContext) {
        let notebook = Notebook::new(3, |_| 100., cx);
        assert_eq!(notebook.handle.max_offset().y, px(0.));
    }

    #[gpui::test]
    fn test_thumb_follows_cursor_while_dragging(cx: &mut TestAppContext) {
        let mut notebook = Notebook::new(60, |index| if index < 20 { 70. } else { 700. }, cx);
        let max_offset = notebook.handle.max_offset().y;

        notebook.handle.drag_started();
        for progress in [0.25, 0.5, 0.75] {
            notebook.scroll_to_progress(progress);
            assert_eq!(notebook.handle.max_offset().y, max_offset);
            assert_eq!(notebook.handle.offset().y, -max_offset * progress);
        }
        notebook.handle.drag_ended();
        assert!(notebook.handle.max_offset().y > max_offset);
    }

    #[gpui::test]
    fn test_forgetting_heights(cx: &mut TestAppContext) {
        let mut notebook = Notebook::new(80, |_| 512., cx);
        // Cells at the end are offscreen by the time their height changes.
        notebook.scroll_to_progress(1.);
        notebook.scroll_to_progress(0.);
        notebook.cell_height = |_| 128.;
        notebook.handle.forget_heights();
        notebook.draw();
        assert_eq!(notebook.handle.max_offset().y, px(80. * 128. - 1080.));
    }

    #[gpui::test]
    fn test_dragging_never_moves_against_the_cursor(cx: &mut TestAppContext) {
        let layouts: [(usize, fn(usize) -> f32); 3] = [
            (60, |_| 128.),
            (60, |index| if index % 2 == 0 { 70. } else { 700. }),
            (6, |index| if index == 3 { 4000. } else { 70. }),
        ];
        for (cell_count, cell_height) in layouts {
            let mut notebook = Notebook::new(cell_count, cell_height, cx);
            let scroll_top = |notebook: &Notebook| {
                let scroll_top = notebook.cell_list.logical_scroll_top();
                (scroll_top.item_ix, scroll_top.offset_in_item)
            };

            let is_above = |a: (usize, Pixels), b: (usize, Pixels)| {
                a.0 < b.0 || a.0 == b.0 && a.1 + px(0.01) < b.1
            };

            notebook.handle.drag_started();
            let mut previous = scroll_top(&notebook);
            for step in (0..=100).chain((0..100).rev()) {
                let moving_down = -notebook.handle.offset().y / notebook.handle.max_offset().y
                    < step as f32 / 100.;
                notebook.scroll_to_progress(step as f32 / 100.);
                let current = scroll_top(&notebook);
                if moving_down {
                    assert!(
                        !is_above(current, previous),
                        "{current:?} is above {previous:?}"
                    );
                } else {
                    assert!(
                        !is_above(previous, current),
                        "{current:?} is below {previous:?}"
                    );
                }

                notebook.scroll_to_progress(step as f32 / 100.);
                assert_eq!(scroll_top(&notebook), current, "moved without the cursor");
                previous = current;
            }
            assert_eq!(previous, (0, px(0.)));
        }
    }

    #[gpui::test]
    fn test_dragging_does_not_skip_tall_cells(cx: &mut TestAppContext) {
        let layouts: [(usize, fn(usize) -> f32); 2] = [
            (6, |index| if index == 3 { 4000. } else { 70. }),
            (60, |index| if index == 59 { 5000. } else { 70. }),
        ];
        for (cell_count, cell_height) in layouts {
            let mut notebook = Notebook::new(cell_count, cell_height, cx);
            let scrolled_distance = |notebook: &Notebook| {
                let scroll_top = notebook.cell_list.logical_scroll_top();
                px((0..scroll_top.item_ix).map(cell_height).sum()) + scroll_top.offset_in_item
            };

            notebook.handle.drag_started();
            let mut previous = scrolled_distance(&notebook);
            for step in 1..=500 {
                notebook.scroll_to_progress(step as f32 / 500.);
                let current = scrolled_distance(&notebook);
                assert!(current - previous < px(VIEWPORT_HEIGHT));
                previous = current;
            }
        }
    }

    #[gpui::test]
    fn test_dragging_several_times_between_redraws(cx: &mut TestAppContext) {
        let mut notebook = Notebook::new(80, |_| 128., cx);
        let max_offset = notebook.handle.max_offset().y;
        notebook.handle.drag_started();
        for progress in [0.1, 0.2, 0.3, 0.4] {
            notebook
                .handle
                .set_offset(point(px(0.), -max_offset * progress));
        }
        notebook.scroll_to_progress(0.5);
        assert_eq!(notebook.cell_list.logical_scroll_top().item_ix, 35);
    }

    #[gpui::test]
    fn test_scrolling_before_heights_are_known(cx: &mut TestAppContext) {
        let notebook = Notebook::new(80, |_| 128., cx);
        notebook.handle.forget_heights();
        notebook.handle.set_offset(point(px(0.), px(-10.)));
        assert_eq!(
            notebook.cell_list.logical_scroll_top(),
            ListOffset::default()
        );
    }
}
