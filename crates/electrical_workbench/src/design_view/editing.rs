use engineering_engine::{Recovery, SaveMode};
use serde_json::Value;
use workspace::item::SaveOptions;

use super::*;

/// The grid of symbols and wires, in millimetres: 50 mils.
const SHEET_GRID: f32 = 1.27;
pub(super) const BOARD_GRIDS: [f32; 6] = [1.27, 1., 0.5, 0.25, 0.1, 0.05];
/// How far the mouse moves before a press becomes a drag.
const DRAG_THRESHOLD: f32 = 3.;

actions!(
    electrical_workbench,
    [
        /// Undoes the last change of the design.
        Undo,
        /// Redoes the last undone change of the design.
        Redo,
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

pub(super) struct Notice {
    text: SharedString,
    is_error: bool,
}

fn snapped(offset: [f32; 2], grid: f32) -> [f32; 2] {
    offset.map(|side| (side / grid).round() * grid)
}

fn nanometres(position: [f32; 2]) -> [i64; 2] {
    // Millimetres in single precision end in digits that nobody chose.
    position.map(|side| (f64::from(side) * 10_000.).round() as i64 * 100)
}

impl DesignView {
    fn grid(&self) -> f32 {
        if self.is_board() {
            self.board_grid
        } else {
            SHEET_GRID
        }
    }

    pub(super) fn is_inspecting(&self, cx: &App) -> bool {
        match &self.inspector {
            Some(Ok(inspector)) => inspector.read(cx).is_editing(),
            _ => false,
        }
    }

    pub(super) fn show_error(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        log::warn!("the design was not changed: {error:#}");
        self.notice = Some(Notice {
            text: format!("{error:#}").into(),
            is_error: true,
        });
        cx.notify();
    }

    /// Runs a command that changes the design, and shows why it was refused.
    pub(super) fn change_design(
        &mut self,
        command: &'static str,
        arguments: Value,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session.clone() else {
            return;
        };
        if let Err(error) = self.prepare_change(&session, cx) {
            self.highlight_offset = [0.; 2];
            self.show_error(&error, cx);
            return;
        }
        self.notice = None;
        let changed = session.update(cx, |session, cx| session.run(command, arguments, cx));
        cx.spawn(async move |this, cx| {
            if let Err(error) = changed.await
                && let Err(closed) = this.update(cx, |this, cx| {
                    this.highlight_offset = [0.; 2];
                    this.show_error(&error, cx);
                })
            {
                log::debug!("the design closed before its change ended: {closed}");
            }
        })
        .detach();
    }

    fn prepare_change(
        &mut self,
        session: &Entity<EngineSession>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        ensure!(
            session.read(cx).state().recoverable.is_empty(),
            "Restore or discard the recovered work first."
        );
        if self.reservation.is_none() {
            let project = self.project.read(cx);
            self.reservation = Some(project.reserve_local_edit(&self.project_path, cx)?);
        }
        Ok(())
    }

    fn edit_selection(&mut self, edit: Edit, cx: &mut Context<Self>) {
        if self.selection.is_empty() || self.drag.is_some() {
            return;
        }
        let center = (self.selection.len() > 1)
            .then(|| self.highlight.as_ref()?.content)
            .flatten()
            .map(|content| nanometres(snapped(content.middle(), self.grid())));
        let command = edit.command(self.is_board(), &self.selection, center);
        if let Some((command, arguments)) = command {
            self.change_design(command, arguments, cx);
        }
    }

    pub(super) fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        if self.can_undo(cx) {
            self.change_design("undo", json!({}), cx);
        }
    }

    pub(super) fn redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        if self.can_redo(cx) {
            self.change_design("redo", json!({}), cx);
        }
    }

    fn can_undo(&self, cx: &App) -> bool {
        let session = self.session.as_ref();
        session.is_some_and(|session| session.read(cx).state().undo_depth > 0)
    }

    fn can_redo(&self, cx: &App) -> bool {
        let session = self.session.as_ref();
        session.is_some_and(|session| session.read(cx).state().redo_depth > 0)
    }

    pub(super) fn edit_actions(&self, view: Div, cx: &mut Context<Self>) -> Div {
        view.on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(|this, _: &RotateCounterclockwise, _, cx| {
                this.edit_selection(Edit::Rotate { clockwise: false }, cx)
            }))
            .on_action(cx.listener(|this, _: &RotateClockwise, _, cx| {
                this.edit_selection(Edit::Rotate { clockwise: true }, cx)
            }))
            .on_action(cx.listener(|this, _: &MirrorHorizontally, _, cx| {
                let left_to_right = true;
                this.edit_selection(Edit::Mirror { left_to_right }, cx)
            }))
            .on_action(cx.listener(|this, _: &MirrorVertically, _, cx| {
                let left_to_right = false;
                this.edit_selection(Edit::Mirror { left_to_right }, cx)
            }))
            .on_action(
                cx.listener(|this, _: &FlipSide, _, cx| this.edit_selection(Edit::FlipSide, cx)),
            )
            .on_action(cx.listener(|this, _: &Delete, _, cx| this.edit_selection(Edit::Delete, cx)))
            .on_action(cx.listener(|this, _: &Move, _, cx| this.start_following_mouse(cx)))
    }

    fn position_of(&self, point: Point<Pixels>) -> Option<[f32; 2]> {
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
        self.highlight_offset = snapped(offset, self.grid());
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
        if self.drag.is_some() {
            self.has_dragged = true;
            self.cancel_drag(cx);
        } else {
            self.select(Vec::new(), false, cx);
        }
    }

    pub(super) fn save_design(
        &mut self,
        options: SaveOptions,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(session) = self
            .session
            .clone()
            .filter(|session| session.read(cx).has_unsaved_changes())
        else {
            return Task::ready(Ok(()));
        };
        let mode = if options.autosave {
            SaveMode::Checked
        } else {
            SaveMode::Unfinished
        };
        let saved = session.update(cx, |session, cx| session.save(mode, cx));
        cx.spawn(async move |this, cx| {
            let outcome = match saved.await {
                // Unfinished work stays unsaved until a person saves it.
                Err(error) if mode == SaveMode::Checked => {
                    log::info!("the design was not saved automatically: {error:#}");
                    return Ok(());
                }
                outcome => outcome?,
            };
            this.update(cx, |this, cx| {
                this.notice = (!outcome.unfinished.is_empty()).then(|| Notice {
                    text: format!(
                        "Saved. The checks found new problems: {}.",
                        outcome.unfinished.join(", ")
                    )
                    .into(),
                    is_error: false,
                });
                cx.notify();
            })
        })
    }

    fn discard_changes(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let discarded = session.update(cx, |session, cx| session.discard_changes(cx));
        self.report(discarded, cx);
    }

    fn recover(&mut self, recovery: Recovery, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let recovered = session.update(cx, |session, cx| session.recover(recovery, cx));
        self.report(recovered, cx);
    }

    fn report(&mut self, task: Task<Result<()>>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let shown = this.update(cx, |this, cx| match &result {
                Ok(()) => this.notice = None,
                Err(error) => this.show_error(error, cx),
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its change ended: {error}");
            }
        })
        .detach();
    }

    pub(super) fn handle_project_event(
        &mut self,
        _: Entity<Project>,
        event: &project::Event,
        cx: &mut Context<Self>,
    ) {
        let project::Event::WorktreeUpdatedEntries(_, changes) = event else {
            return;
        };
        let is_design = changes.iter().any(|(path, _, _)| {
            path.extension()
                .is_some_and(|extension| extension.starts_with("kicad_"))
        });
        let Some(session) = self
            .session
            .clone()
            .filter(|session| is_design && *session.read(cx).status() == EngineStatus::Ready)
        else {
            return;
        };
        let checked = session.update(cx, |session, cx| session.check_disk(cx));
        cx.background_spawn(async move {
            if let Err(error) = checked.await {
                log::warn!("could not read the changed files again: {error:#}");
            }
        })
        .detach();
    }

    pub(super) fn render_toolbar(&self, cx: &Context<Self>) -> impl IntoElement {
        let has_selection = !self.selection.is_empty();
        let button = |id: &'static str,
                      icon: IconName,
                      label: &'static str,
                      action: &dyn gpui::Action,
                      is_enabled: bool,
                      needs: &'static str| {
            let action = action.boxed_clone();
            let shown = action.boxed_clone();
            let focus_handle = self.focus_handle.clone();
            IconButton::new(id, icon)
                .icon_size(IconSize::Small)
                .disabled(!is_enabled)
                .tooltip(move |_, cx| {
                    if is_enabled {
                        Tooltip::for_action(label, &*shown, cx)
                    } else {
                        Tooltip::with_meta(label, Some(&*shown), needs, cx)
                    }
                })
                .on_click(move |_, window, cx| {
                    window.focus(&focus_handle, cx);
                    window.dispatch_action(action.boxed_clone(), cx);
                })
        };
        let edit = |id, icon, label, action: &dyn gpui::Action| {
            button(
                id,
                icon,
                label,
                action,
                has_selection,
                "Select an item first",
            )
        };
        let grid = self.board_grid;
        let this = cx.weak_entity();
        h_flex()
            .flex_none()
            .w_full()
            .px_2()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().toolbar_background)
            .child(button(
                "undo",
                IconName::Undo,
                "Undo",
                &Undo,
                self.can_undo(cx),
                "Nothing to undo",
            ))
            .child(button(
                "redo",
                IconName::Redo,
                "Redo",
                &Redo,
                self.can_redo(cx),
                "Nothing to redo",
            ))
            .child(ui::Divider::vertical())
            .child(edit("move", IconName::Crosshair, "Move", &Move))
            .child(edit(
                "rotate-counterclockwise",
                IconName::RotateCcw,
                "Rotate Counterclockwise",
                &RotateCounterclockwise,
            ))
            .child(edit(
                "rotate-clockwise",
                IconName::RotateCw,
                "Rotate Clockwise",
                &RotateClockwise,
            ))
            .child(edit(
                "mirror-horizontally",
                IconName::MirrorHorizontal,
                "Mirror Horizontally",
                &MirrorHorizontally,
            ))
            .child(edit(
                "mirror-vertically",
                IconName::MirrorVertical,
                "Mirror Vertically",
                &MirrorVertically,
            ))
            .when(self.is_board(), |toolbar| {
                toolbar.child(edit(
                    "flip-side",
                    IconName::FlipSide,
                    "Flip to Other Side",
                    &FlipSide,
                ))
            })
            .child(edit("delete", IconName::Trash, "Delete", &Delete))
            .when(self.is_board(), |toolbar| {
                toolbar.child(ui::Divider::vertical()).child(
                    ui::PopoverMenu::new("board-grid")
                        .trigger(
                            Button::new("board-grid-button", format!("Grid {grid} mm"))
                                .label_size(LabelSize::Small)
                                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                        )
                        .menu(move |window, cx| {
                            let this = this.clone();
                            Some(ContextMenu::build(window, cx, move |menu, _, _| {
                                BOARD_GRIDS.into_iter().fold(menu, |menu, grid| {
                                    let this = this.clone();
                                    menu.entry(format!("{grid} mm"), None, move |_, cx| {
                                        let set = this.update(cx, |this, cx| {
                                            this.board_grid = grid;
                                            cx.notify();
                                        });
                                        if let Err(error) = set {
                                            log::debug!("the design closed: {error}");
                                        }
                                    })
                                })
                            }))
                        }),
                )
            })
    }

    /// The messages above the canvas, most urgent first.
    pub(super) fn render_notices(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let mut notices = Vec::new();
        let row = |text: SharedString, color: Color| {
            h_flex()
                .flex_none()
                .w_full()
                .px_2()
                .py_1()
                .gap_2()
                .border_b_1()
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().surface_background)
                .child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::Small)
                        .color(color),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Label::new(text).size(LabelSize::Small)),
                )
        };
        let Some(session) = &self.session else {
            return notices;
        };
        let session = session.read(cx);
        let state = session.state();
        if !state.recoverable.is_empty() {
            let text = format!(
                "Unsaved work from an earlier session was found in {}.",
                state.recoverable.join(", ")
            );
            notices.push(
                row(text.into(), Color::Warning)
                    .child(
                        Button::new("restore-work", "Restore")
                            .style(ButtonStyle::Filled)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.recover(Recovery::Restore, cx)),
                            ),
                    )
                    .child(Button::new("discard-work", "Discard").on_click(
                        cx.listener(|this, _, _, cx| this.recover(Recovery::Discard, cx)),
                    ))
                    .into_any_element(),
            );
        }
        if !state.changed_on_disk.is_empty() && session.has_unsaved_changes() {
            let text = format!(
                "{} changed on disk. Zee will not save over it.",
                state.changed_on_disk.join(", ")
            );
            notices.push(
                row(text.into(), Color::Warning)
                    .child(
                        Button::new("reload-design", "Discard My Changes and Reload")
                            .on_click(cx.listener(|this, _, _, cx| this.discard_changes(cx))),
                    )
                    .into_any_element(),
            );
        }
        if !state.problems.is_empty() {
            let text = format!("Not everything was read: {}", state.problems.join("; "));
            notices.push(row(text.into(), Color::Warning).into_any_element());
        }
        if let Some(notice) = &self.notice {
            let color = if notice.is_error {
                Color::Error
            } else {
                Color::Warning
            };
            notices.push(
                row(notice.text.clone(), color)
                    .child(
                        IconButton::new("dismiss-notice", IconName::Close)
                            .icon_size(IconSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.notice = None;
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        }
        notices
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
