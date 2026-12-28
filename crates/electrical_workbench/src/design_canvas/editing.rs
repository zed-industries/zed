use std::rc::Rc;

use super::*;

/// The grid of symbols and wires, in millimetres: 50 mils.
const SHEET_GRID: f32 = 1.27;
pub(super) const BOARD_GRIDS: [f32; 6] = [1.27, 1., 0.5, 0.25, 0.1, 0.05];
/// How far the mouse moves before a press becomes a drag.
const DRAG_THRESHOLD: f32 = 3.;

actions!(
    electrical_workbench,
    [
        /// Rotates the selected items by 90 degrees, counterclockwise.
        RotateCounterclockwise,
        /// Rotates the selected items by 90 degrees, clockwise.
        RotateClockwise,
        /// Mirrors the selected items from left to right.
        MirrorHorizontally,
        /// Mirrors the selected items from top to bottom.
        MirrorVertically,
        /// Moves the selected items to the other side of the board.
        FlipSide,
        /// Deletes the selected items.
        Delete,
        /// Moves the selected items with the mouse until the next click.
        Move,
    ]
);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Edit {
    Rotate {
        clockwise: bool,
    },
    Mirror {
        left_to_right: bool,
    },
    FlipSide,
    Delete,
    /// By an offset in nanometres.
    Move([i64; 2]),
}

impl Edit {
    /// The command of the engine, which differs between boards and sheets.
    /// The center is needed for several board items, which have no common one.
    fn command(
        self,
        is_board: bool,
        ids: &[SharedString],
        center: Option<[i64; 2]>,
    ) -> Option<(&'static str, Value)> {
        let (command, mut arguments) = match (self, is_board) {
            (Edit::Rotate { clockwise }, true) => {
                let angle = if clockwise { -90 } else { 90 };
                ("board_item_rotate", json!({ "angle": angle }))
            }
            (Edit::Rotate { clockwise }, false) => {
                ("item_rotate", json!({ "clockwise": clockwise }))
            }
            (Edit::Mirror { left_to_right }, _) => {
                let flip = if left_to_right {
                    "left_right"
                } else {
                    "top_bottom"
                };
                let command = if is_board {
                    "board_item_mirror"
                } else {
                    "item_mirror"
                };
                (command, json!({ "flip": flip }))
            }
            (Edit::FlipSide, true) => ("board_item_flip", json!({})),
            (Edit::FlipSide, false) => return None,
            (Edit::Delete, true) => ("board_item_delete", json!({})),
            (Edit::Delete, false) => ("item_delete", json!({})),
            // Dragging keeps the wires of a schematic connected.
            (Edit::Move([x, y]), false) => ("item_drag", json!({ "dx": x, "dy": y })),
            (Edit::Move([x, y]), true) => ("item_move", json!({ "dx": x, "dy": y })),
        };
        arguments["ids"] = json!(ids);
        if let Some(center) = center
            && matches!(
                command,
                "board_item_rotate" | "board_item_mirror" | "board_item_flip"
            )
        {
            arguments["center"] = json!(center);
        }
        Some((command, arguments))
    }
}

pub(super) struct Drag {
    /// Where the drag began, in millimetres.
    start: [f32; 2],
    /// Whether the items to drag are known. The engine looks them up when the
    /// drag begins on an item that was not selected.
    is_ready: bool,
    /// Whether the items follow the mouse without a pressed button.
    follows_mouse: bool,
}

pub(super) fn snapped(offset: [f32; 2], grid: f32) -> [f32; 2] {
    offset.map(|side| (side / grid).round() * grid)
}

pub(super) fn nanometres(position: [f32; 2]) -> [i64; 2] {
    // Millimetres in single precision end in digits that nobody chose.
    position.map(|side| (f64::from(side) * 10_000.).round() as i64 * 100)
}

impl DesignCanvas {
    pub(super) fn grid(&self, cx: &App) -> f32 {
        if self.is_board(cx) {
            self.board_grid
        } else {
            SHEET_GRID
        }
    }

    /// Runs a command that changes the design. When it is refused, the
    /// highlight returns to the items, which have not moved.
    pub(super) fn change(
        &mut self,
        command: &'static str,
        arguments: Value,
        cx: &mut Context<Self>,
    ) {
        let changed = self
            .design
            .update(cx, |design, cx| design.change(command, arguments, cx));
        cx.spawn(async move |this, cx| {
            if changed.await.is_none()
                && let Err(closed) = this.update(cx, |this, cx| {
                    this.highlight_offset = [0.; 2];
                    cx.notify();
                })
            {
                log::debug!("the design closed before its change ended: {closed}");
            }
        })
        .detach();
    }

    fn edit_selection(&mut self, edit: Edit, cx: &mut Context<Self>) {
        if self.tool.is_some() {
            self.turn_tool(edit, cx);
            return;
        }
        if self.selection.is_empty() || self.drag.is_some() {
            return;
        }
        let center = (self.selection.len() > 1)
            .then(|| self.highlight.as_ref()?.content)
            .flatten()
            .map(|content| nanometres(snapped(content.middle(), self.grid(cx))));
        let command = edit.command(self.is_board(cx), &self.selection, center);
        if let Some((command, arguments)) = command {
            self.change(command, arguments, cx);
        }
    }

    pub(super) fn edit_actions(canvas: &Entity<Self>, view: Div, window: &Window) -> Div {
        view.on_action(
            window.listener_for(canvas, |this, _: &RotateCounterclockwise, _, cx| {
                this.edit_selection(Edit::Rotate { clockwise: false }, cx)
            }),
        )
        .on_action(
            window.listener_for(canvas, |this, _: &RotateClockwise, _, cx| {
                this.edit_selection(Edit::Rotate { clockwise: true }, cx)
            }),
        )
        .on_action(
            window.listener_for(canvas, |this, _: &MirrorHorizontally, _, cx| {
                let left_to_right = true;
                this.edit_selection(Edit::Mirror { left_to_right }, cx)
            }),
        )
        .on_action(
            window.listener_for(canvas, |this, _: &MirrorVertically, _, cx| {
                let left_to_right = false;
                this.edit_selection(Edit::Mirror { left_to_right }, cx)
            }),
        )
        .on_action(window.listener_for(canvas, |this, _: &FlipSide, _, cx| {
            this.edit_selection(Edit::FlipSide, cx)
        }))
        .on_action(window.listener_for(canvas, |this, _: &Delete, _, cx| {
            this.edit_selection(Edit::Delete, cx)
        }))
        .on_action(window.listener_for(canvas, |this, _: &Move, _, cx| {
            this.start_following_mouse(cx)
        }))
    }

    pub(super) fn edit_tools(&self, cx: &Context<Self>) -> Vec<Tool> {
        let has_target = !self.selection.is_empty() || self.tool.is_some();
        let needs = (!has_target).then_some("Select an item first");
        let mut buttons = vec![
            ToolButton::new("move", IconName::Crosshair, "Move", Move),
            ToolButton::new(
                "rotate-counterclockwise",
                IconName::RotateCcw,
                "Rotate Counterclockwise",
                RotateCounterclockwise,
            ),
            ToolButton::new(
                "rotate-clockwise",
                IconName::RotateCw,
                "Rotate Clockwise",
                RotateClockwise,
            ),
            ToolButton::new(
                "mirror-horizontally",
                IconName::MirrorHorizontal,
                "Mirror Horizontally",
                MirrorHorizontally,
            ),
            ToolButton::new(
                "mirror-vertically",
                IconName::MirrorVertical,
                "Mirror Vertically",
                MirrorVertically,
            ),
        ];
        let is_board = self.is_board(cx);
        if is_board {
            buttons.push(ToolButton::new(
                "flip-side",
                IconName::FlipSide,
                "Flip to Other Side",
                FlipSide,
            ));
        }
        buttons.push(ToolButton::new("delete", IconName::Trash, "Delete", Delete));
        let mut tools: Vec<_> = buttons
            .into_iter()
            .map(|button| Tool::Button(button.unavailable(needs)))
            .collect();
        if is_board {
            let this = cx.weak_entity();
            let choices = BOARD_GRIDS.into_iter().map(|grid| {
                let this = this.clone();
                MenuChoice {
                    label: format!("{grid} mm").into(),
                    choose: Rc::new(move |_, cx| {
                        let set = this.update(cx, |this, cx| {
                            this.board_grid = grid;
                            cx.notify();
                        });
                        if let Err(error) = set {
                            log::debug!("the design closed: {error}");
                        }
                    }),
                }
            });
            tools.extend([
                Tool::Separator,
                Tool::Menu {
                    id: "board-grid",
                    label: format!("Grid {} mm", self.board_grid).into(),
                    choices: choices.collect(),
                },
            ]);
        }
        tools
    }

    pub(super) fn position_of(&self, point: Point<Pixels>) -> Option<[f32; 2]> {
        let bounds = self.canvas_bounds;
        Some(
            self.viewport?
                .position_at(point - bounds.origin, bounds.size),
        )
    }

    fn start_following_mouse(&mut self, cx: &mut Context<Self>) {
        let start = self.pointer.and_then(|pointer| self.position_of(pointer));
        let (Some(start), None, false) = (start, &self.drag, self.selection.is_empty()) else {
            return;
        };
        self.drag = Some(Drag {
            start,
            is_ready: true,
            follows_mouse: true,
        });
        cx.notify();
    }

    pub(super) fn handle_press(&mut self, event: &gpui::MouseDownEvent, cx: &mut Context<Self>) {
        self.has_dragged = false;
        if self.tool.is_some() {
            return;
        }
        if self.drag.as_ref().is_some_and(|drag| drag.follows_mouse) {
            self.finish_drag(cx);
            return;
        }
        self.press = (!event.modifiers.shift).then_some(event.position);
    }

    /// Returns whether the movement belongs to a drag of items.
    pub(super) fn handle_drag(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.pointer = Some(event.position);
        if self.tool.is_some() {
            self.move_tool(cx);
            return false;
        }
        let is_pressed = event.pressed_button == Some(MouseButton::Left);
        if self.drag.is_none() {
            let Some(press) = self.press.filter(|_| is_pressed) else {
                return false;
            };
            let moved = event.position - press;
            if moved.x.as_f32().hypot(moved.y.as_f32()) < DRAG_THRESHOLD {
                return false;
            }
            self.start_drag(press, window, cx);
        }
        let (Some(drag), Some(position)) = (&self.drag, self.position_of(event.position)) else {
            return false;
        };
        if !is_pressed && !drag.follows_mouse {
            // The button was released outside the window.
            self.finish_drag(cx);
            return true;
        }
        let offset = [position[0] - drag.start[0], position[1] - drag.start[1]];
        self.highlight_offset = snapped(offset, self.grid(cx));
        cx.notify();
        true
    }

    fn start_drag(&mut self, press: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.press = None;
        let (Some(start), Some(viewport)) = (self.position_of(press), self.viewport) else {
            return;
        };
        let reach = CLICK_REACH / viewport.scale();
        let is_selected = self
            .highlight
            .as_ref()
            .is_some_and(|highlight| highlight.is_hit(start, reach));
        self.drag = Some(Drag {
            start,
            is_ready: is_selected,
            follows_mouse: false,
        });
        if !is_selected {
            self.find_items(press, Purpose::Drag, window, cx);
        }
    }

    pub(super) fn drag_found(&mut self, ids: Vec<SharedString>, cx: &mut Context<Self>) {
        if self.drag.is_none() {
            return;
        }
        match ids.into_iter().next() {
            Some(id) => {
                let offset = self.highlight_offset;
                self.select(vec![id], false, cx);
                self.highlight_offset = offset;
                if let Some(drag) = &mut self.drag {
                    drag.is_ready = true;
                }
            }
            None => self.cancel_drag(cx),
        }
    }

    pub(super) fn handle_release(&mut self, cx: &mut Context<Self>) {
        self.press = None;
        if self.drag.as_ref().is_some_and(|drag| !drag.follows_mouse) {
            self.finish_drag(cx);
        }
    }

    fn finish_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        self.has_dragged = true;
        let offset = nanometres(self.highlight_offset);
        if drag.is_ready && offset != [0, 0] {
            // The highlight stays where it was dropped until the engine has
            // moved the items there.
            self.edit_selection(Edit::Move(offset), cx);
        } else {
            self.highlight_offset = [0.; 2];
        }
        cx.notify();
    }

    fn cancel_drag(&mut self, cx: &mut Context<Self>) {
        self.drag = None;
        self.highlight_offset = [0.; 2];
        cx.notify();
    }

    pub(super) fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if self.tool.is_some() {
            self.cancel_tool(cx);
        } else if self.drag.is_some() {
            self.has_dragged = true;
            self.cancel_drag(cx);
        } else {
            self.select(Vec::new(), false, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_edits_name_the_command_for_boards_and_for_sheets() {
        let ids = [SharedString::from("one")];
        let command = |edit: Edit, is_board| edit.command(is_board, &ids, Some([100, 200]));
        assert_eq!(
            command(Edit::Rotate { clockwise: true }, true),
            Some((
                "board_item_rotate",
                json!({ "angle": -90, "ids": ["one"], "center": [100, 200] })
            ))
        );
        assert_eq!(
            command(Edit::Rotate { clockwise: true }, false),
            Some(("item_rotate", json!({ "clockwise": true, "ids": ["one"] })))
        );
        assert_eq!(
            command(Edit::Move([5, 6]), false),
            Some(("item_drag", json!({ "dx": 5, "dy": 6, "ids": ["one"] })))
        );
        assert_eq!(command(Edit::FlipSide, false), None);
    }

    #[test]
    fn test_drags_end_on_the_grid() {
        assert_eq!(
            nanometres(snapped([1.3, -2.4], SHEET_GRID)),
            [1_270_000, -2_540_000]
        );
        assert_eq!(nanometres(snapped([0.31, 0.04], 0.1)), [300_000, 0]);
    }
}
