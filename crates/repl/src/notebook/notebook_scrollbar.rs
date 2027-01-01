use std::{cell::RefCell, mem, rc::Rc};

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
    /// Heights of the cells that have been visible at the current width.
    heights: HashMap<CellId, Pixels>,
    total_height: Pixels,
    width: Pixels,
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

impl ScrollHandleState {
    fn forget_heights(&mut self) {
        self.heights.clear();
        self.total_height = px(0.);
    }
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
        if state.width != viewport.size.width {
            // Cells wrap differently now, so heights of the offscreen ones are outdated.
            state.forget_heights();
            state.width = viewport.size.width;
        }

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
            if let Some(known_height) = state.heights.get_mut(cell_id) {
                state.total_height += height - mem::replace(known_height, height);
            } else {
                state.heights.insert(cell_id.clone(), height);
                state.total_height += height;
            }

            let hidden_fraction = |hidden: Pixels| hidden.max(px(0.)) / height.max(px(1.));
            if index == first_visible {
                state.cells_above += hidden_fraction(viewport.top() - cell.top());
            }
            state.cells_below = (cell_order.len() - index - 1) as f32
                + hidden_fraction(cell.bottom() - viewport.bottom());
        }
    }

    pub fn forget_heights(&self) {
        self.state.borrow_mut().forget_heights();
    }

    pub fn forget_height(&self, cell_id: &CellId) {
        let state = &mut *self.state.borrow_mut();
        if let Some(height) = state.heights.remove(cell_id) {
            state.total_height -= height;
        }
    }

    /// Scrolls to a position in cells, e.g. 2.5 is halfway through the third cell.
    fn scroll_to_cell(&self, position: f32) {
        let item_ix = position as usize;
        self.cell_list.scroll_to(ListOffset {
            item_ix,
            offset_in_item: px(0.),
        });
        // The list only provides the height of a cell once it's at or below the scroll top, hence
        // the second scroll. A cell that hasn't been laid out yet has no height, so the list stays
        // at its top.
        if let Some(cell) = self.cell_list.bounds_for_item(item_ix) {
            self.cell_list.scroll_to(ListOffset {
                item_ix,
                offset_in_item: cell.size.height * position.fract(),
            });
        }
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

    /// Scrolls relative to the current position instead of mapping the offset to a cell directly.
    /// The number of hidden cells depends on which cells are visible, so a direct mapping would
    /// change with every scroll, moving the notebook back and forth under a resting cursor.
    fn set_offset(&self, point: Point<Pixels>) {
        let max_offset = self.max_offset().y;
        let previous_offset = self.offset().y;
        let offset = point.y.clamp(-max_offset, px(0.));
        if offset == previous_offset {
            return;
        }

        let scrolling_down = offset < previous_offset;
        let track_scrolled = (offset - previous_offset).abs();
        let track_remaining = if scrolling_down {
            max_offset + previous_offset
        } else {
            -previous_offset
        };
        let fraction = track_scrolled / track_remaining;

        let mut state = self.state.borrow_mut();
        let only_last_cell_hidden = state.cells_below < 1.;
        let cells_scrolled = if scrolling_down {
            state.cells_below * fraction
        } else {
            -state.cells_above * fraction
        };
        // The cursor can move several times before the next layout updates these.
        state.cells_above += cells_scrolled;
        state.cells_below -= cells_scrolled;
        if let Some(drag) = &mut state.drag {
            drag.offset = offset;
        }

        let last_cell = self
            .cell_list
            .bounds_for_item(self.cell_list.item_count().saturating_sub(1));
        if -offset >= max_offset - px(1.) {
            self.cell_list.scroll_to_end();
        } else if scrolling_down
            && only_last_cell_hidden
            && let Some(last_cell) = last_cell
        {
            // The cells at the top can be much shorter than the last one. Scrolling through a
            // fraction of those would leave most of a tall output to the very end of the track.
            let hidden_height = last_cell.bottom() - self.viewport().bottom();
            self.cell_list
                .scroll_by(hidden_height.max(px(0.)) * fraction);
        } else {
            self.scroll_to_cell(state.cells_above);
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
        width: Pixels,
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
                width: px(400.),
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
                size(self.width, px(VIEWPORT_HEIGHT)),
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
    fn test_dragging_follows_cursor(cx: &mut TestAppContext) {
        let layouts: [(usize, fn(usize) -> f32); 3] = [
            (60, |index| if index % 2 == 0 { 70. } else { 700. }),
            (6, |index| if index == 3 { 4000. } else { 70. }),
            (60, |index| if index == 59 { 5000. } else { 70. }),
        ];
        for (cell_count, cell_height) in layouts {
            let mut notebook = Notebook::new(cell_count, cell_height, cx);
            let scrolled_distance = |notebook: &Notebook| {
                let scroll_top = notebook.cell_list.logical_scroll_top();
                (0..scroll_top.item_ix).map(cell_height).sum::<f32>()
                    + f32::from(scroll_top.offset_in_item)
            };

            notebook.handle.drag_started();
            let down = (1..=500).map(|step| (step, 1.));
            let up = (0..500).rev().map(|step| (step, -1.));
            for (step, direction) in down.chain(up) {
                let previous = scrolled_distance(&notebook);
                notebook.scroll_to_progress(step as f32 / 500.);
                let current = scrolled_distance(&notebook);
                let moved = (current - previous) * direction;
                assert!(moved > -0.01, "moved {moved}px against the cursor");
                assert!(moved < VIEWPORT_HEIGHT, "skipped {moved}px");

                notebook.scroll_to_progress(step as f32 / 500.);
                assert_eq!(scrolled_distance(&notebook), current);
            }
            assert_eq!(scrolled_distance(&notebook), 0.);
        }
    }

    #[gpui::test]
    fn test_offscreen_cells_shrinking(cx: &mut TestAppContext) {
        for resize in [true, false] {
            let mut notebook = Notebook::new(80, |index| if index < 40 { 128. } else { 512. }, cx);
            notebook.scroll_to_progress(1.);
            notebook.scroll_to_progress(0.);
            assert!(notebook.handle.max_offset().y > px(80. * 128. - VIEWPORT_HEIGHT));

            notebook.cell_height = |_| 128.;
            if resize {
                notebook.width += px(1.);
            } else {
                notebook.handle.forget_heights();
            }
            notebook.draw();
            assert_eq!(
                notebook.handle.max_offset().y,
                px(80. * 128. - VIEWPORT_HEIGHT)
            );
            notebook.scroll_to_progress(0.5);
            assert_eq!(notebook.cell_list.logical_scroll_top().item_ix, 35);
        }
    }

    #[gpui::test]
    fn test_deleting_cell_keeps_other_heights(cx: &mut TestAppContext) {
        let mut notebook = Notebook::new(20, |index| if index < 10 { 128. } else { 512. }, cx);
        for index in 0..20 {
            notebook.cell_list.scroll_to_reveal_item(index);
            notebook.draw();
        }

        notebook.cell_list.splice(19..20, 0);
        let deleted_cell = notebook.cell_order.remove(19);
        notebook.handle.forget_height(&deleted_cell);
        notebook.draw();
        assert_eq!(
            notebook.handle.max_offset().y,
            px(10. * 128. + 9. * 512. - VIEWPORT_HEIGHT)
        );
    }
}
