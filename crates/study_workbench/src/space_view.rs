//! The wind tunnel with three dimensions, and what a person does in it.

use std::{rc::Rc, sync::Arc};

use engineering_workbench::{LiveCanvas as _, ZoomToFit, camera::Camera, canvas_error};
#[cfg(target_os = "macos")]
use engineering_workbench::{depth_canvas::color, native_canvas::NativeCanvas};
use gpui::{
    Bounds, DismissEvent, Entity, Focusable as _, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PinchEvent, Pixels, Point, ScrollDelta, ScrollEvent, Size, Subscription, Window,
    anchored, canvas, deferred, point,
};
use serde_json::json;
use ui::{ContextMenu, prelude::*};

#[cfg(target_os = "macos")]
use crate::space_renderer::{Frame, SpaceRenderer};
use crate::{
    Study, StudyCanvas,
    space::{Mesh, Space},
    tunnel::render_legend,
};

pub const ZOOM_STEP: f32 = 1.25;
/// How far a scroll has to go to zoom by a factor of e.
const SCROLL_PER_ZOOM: f32 = 300.;
const WHEEL_LINE: Pixels = px(20.);
/// How far the mouse moves before a press becomes a drag, in points.
const DRAG_THRESHOLD: f32 = 3.;
/// The charts of the probe come after all others.
const FIRST_PROBE_CHART: usize = 1000;
const HINT: &str = "Drag a layer to move it, click it to place the probe, and right-click it to centre it. Drag beside it to turn the tunnel.";

#[derive(Default)]
pub struct SpaceView {
    /// The shape that the engine need not send again.
    mesh: Option<(u64, Arc<Mesh>)>,
    pub camera: Option<Camera>,
    pub bounds: Bounds<Pixels>,
    gesture: Option<Gesture>,
    /// The menu of a layer, and where it was opened.
    menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    #[cfg(target_os = "macos")]
    canvas: NativeCanvas<SpaceRenderer>,
}

struct Gesture {
    start: Point<Pixels>,
    last: Point<Pixels>,
    button: MouseButton,
    motion: Motion,
    has_moved: bool,
}

#[derive(Clone, Copy)]
enum Motion {
    Orbit,
    Pan,
    /// Moves the layer from a share of the tunnel.
    Layer {
        index: usize,
        from: f32,
        is_known: bool,
    },
}

impl SpaceView {
    pub fn known_shape(&self) -> Option<u64> {
        self.mesh.as_ref().map(|(id, _)| *id)
    }

    pub fn forget_shape(&mut self) {
        self.mesh = None;
        self.gesture = None;
        self.menu = None;
    }

    fn learn_shape(&mut self, space: &Space) {
        if self.known_shape() != Some(space.shape_id)
            && let Some(shape) = &space.shape
        {
            self.mesh = Some((space.shape_id, Arc::new(Mesh::new(shape))));
        }
    }
}

impl<S: Study> StudyCanvas<S> {
    fn change_camera(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Camera, Size<Pixels>),
    ) {
        if let Some(camera) = &mut self.space.camera {
            change(camera, self.space.bounds.size);
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn has_layer_menu(&self) -> bool {
        self.space.menu.is_some()
    }

    pub(crate) fn zoom_by(&mut self, factor: f32, cx: &mut Context<Self>) {
        self.change_camera(cx, |camera, size| {
            camera.zoom(factor, point(size.width / 2., size.height / 2.), size)
        });
    }

    pub(crate) fn zoom_to_fit(&mut self, _: &ZoomToFit, _: &mut Window, cx: &mut Context<Self>) {
        self.space.camera = None;
        cx.notify();
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(WHEEL_LINE);
        let position = event.position - self.space.bounds.origin;
        // As in Mechanical CAD, a trackpad pans and a wheel zooms.
        let is_wheel = matches!(event.delta, ScrollDelta::Lines(_));
        self.change_camera(cx, |camera, size| {
            if is_wheel || event.modifiers.platform || event.modifiers.control {
                let factor = (delta.y.as_f32() / SCROLL_PER_ZOOM).exp();
                camera.zoom(factor, position, size);
            } else if event.modifiers.shift {
                camera.orbit(delta);
            } else {
                camera.pan(delta);
            }
        });
        cx.stop_propagation();
    }

    fn handle_pinch(&mut self, event: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        let position = event.position - self.space.bounds.origin;
        self.change_camera(cx, |camera, size| {
            camera.zoom(1. + event.delta, position, size)
        });
        cx.stop_propagation();
    }

    /// The layer under the mouse, and the place on it as shares of the tunnel.
    fn layer_at(&self, position: Point<Pixels>) -> Option<(usize, [f32; 3])> {
        let space = self.live().frame.as_ref()?.space()?;
        let view = &self.space;
        let ray = view
            .camera?
            .ray(position - view.bounds.origin, view.bounds.size);
        let (index, place) = space.layer_at(ray)?;
        Some((index, space.shares(place)))
    }

    /// Moves a layer to a share of the tunnel, as one step to undo.
    pub(crate) fn place_layer(&mut self, index: usize, place: f32, cx: &mut Context<Self>) {
        self.change("move_layer", json!({ "layer": index, "place": place }), cx);
    }

    fn open_layer_menu(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let frame = self.live().frame.clone();
        let space = frame.as_ref().and_then(|frame| frame.space());
        let (Some(space), Some((index, _))) = (space, self.layer_at(event.position)) else {
            return;
        };
        let Some(ways) = space
            .layers
            .get(index)
            .and_then(|layer| space.ways.get(layer.axis))
        else {
            return;
        };
        let this = cx.weak_entity();
        let entry = move |menu: ContextMenu, label: SharedString, place: f32| {
            let this = this.clone();
            menu.entry(label, None, move |_, cx| {
                let placed = this.update(cx, |this, cx| this.place_layer(index, place, cx));
                if let Err(error) = placed {
                    log::debug!("the study closed before the choice: {error}");
                }
            })
        };
        let part = &space.part;
        let on_part = space.share_from_centre(index, 0.);
        let menu = ContextMenu::build(window, cx, |mut menu, _, _| {
            if let Some(place) = on_part {
                menu = entry(menu, format!("Centre on the {part}").into(), place);
            }
            menu = entry(menu, "Centre in the Tunnel".into(), 0.5);
            menu = menu.separator().header(format!("Offset From the {part}"));
            for (way, sign) in ways.iter().zip([-1., 1.]) {
                let offsets = space.offsets.iter().filter_map(|(name, far)| {
                    let place = space.share_from_centre(index, sign * far)?;
                    Some((name.clone(), place))
                });
                let offsets: Vec<_> = offsets.collect();
                // The part can lie too close to the end of the tunnel.
                if !offsets.is_empty() {
                    let entry = entry.clone();
                    menu = menu.submenu(way.clone(), move |menu, _, _| {
                        let offsets = offsets.iter().cloned();
                        offsets.fold(menu, |menu, (name, place)| entry(menu, name, place))
                    });
                }
            }
            menu
        });
        window.focus(&menu.focus_handle(cx), cx);
        let dismissed = cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, window, cx| {
            this.space.menu = None;
            window.focus(&this.focus_handle, cx);
            cx.notify();
        });
        self.space.gesture = None;
        self.space.menu = Some((menu, event.position, dismissed));
        cx.notify();
    }

    fn handle_press(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        let frame = self.live().frame.clone();
        let Some(space) = frame.as_ref().and_then(|frame| frame.space()) else {
            return;
        };
        let motion = if event.button == MouseButton::Middle || event.modifiers.shift {
            Motion::Pan
        } else if let Some((index, _)) = self.layer_at(event.position)
            && let Some(camera) = &self.space.camera
            && space.layer_moved(index, camera, Point::default()).is_some()
            && let Some(from) = space.layer_share(index)
        {
            Motion::Layer {
                index,
                from,
                is_known: false,
            }
        } else {
            Motion::Orbit
        };
        self.space.gesture = Some(Gesture {
            start: event.position,
            last: event.position,
            button: event.button,
            motion,
            has_moved: false,
        });
        cx.stop_propagation();
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(gesture) = &mut self.space.gesture else {
            return;
        };
        if event.pressed_button != Some(gesture.button) {
            // The button was released outside the window.
            self.space.gesture = None;
            return;
        }
        let moved = event.position - gesture.start;
        if !gesture.has_moved && moved.x.as_f32().hypot(moved.y.as_f32()) < DRAG_THRESHOLD {
            return;
        }
        gesture.has_moved = true;
        let delta = event.position - gesture.last;
        gesture.last = event.position;
        match &mut gesture.motion {
            Motion::Orbit => self.change_camera(cx, |camera, _| camera.orbit(delta)),
            Motion::Pan => self.change_camera(cx, |camera, _| camera.pan(delta)),
            Motion::Layer {
                index,
                from,
                is_known,
            } => {
                let frame = self.live.frame.clone();
                let space = frame.as_ref().and_then(|frame| frame.space());
                let (Some(space), Some(camera)) = (space, &self.space.camera) else {
                    return;
                };
                let Some(along) = space.layer_moved(*index, camera, moved) else {
                    return;
                };
                let place = (*from + along).clamp(0., 1.);
                let is_first = !std::mem::replace(is_known, true);
                let arguments = json!({ "layer": *index, "place": place });
                self.drag("move_layer", arguments, is_first, cx);
            }
        }
    }

    fn handle_release(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if let Some(gesture) = self.space.gesture.take()
            && !gesture.has_moved
            && gesture.button == MouseButton::Left
            && let Some((_, at)) = self.layer_at(position)
        {
            self.change("place_probe", json!({ "at": at }), cx);
        }
        cx.notify();
    }

    #[cfg(all(target_os = "macos", not(test)))]
    fn native_canvas(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<gpui::NativeView, SharedString> {
        self.space.canvas.view(window, cx)
    }

    /// Only the main thread can make a native view, and tests run on others.
    #[cfg(any(test, not(target_os = "macos")))]
    fn native_canvas(
        &mut self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Result<gpui::Empty, SharedString> {
        Ok(gpui::Empty)
    }

    fn paint_space(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.space.bounds = bounds;
        let frame = self.live().frame.clone();
        let Some(space) = frame.as_ref().and_then(|frame| frame.space()) else {
            return;
        };
        self.space.camera.get_or_insert_with(|| {
            let mut camera = Camera::new();
            camera.fit(space.extent(), bounds.size);
            camera
        });
        #[cfg(target_os = "macos")]
        if let Some(frame) = self.space_frame(cx) {
            self.space.canvas.show(frame, bounds.size, window, cx);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (window, cx);
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn space_frame(&self, cx: &App) -> Option<Frame> {
        let colors = cx.theme().colors();
        Some(Frame {
            shown: self.live().frame.clone()?,
            mesh: self.space.mesh.as_ref()?.1.clone(),
            camera: self.space.camera?,
            background: color(colors.editor_background),
            part: color(colors.text_muted),
            walls: color(colors.text_muted.opacity(0.5)),
            smoke: color(colors.text.opacity(0.6)),
            probe: color(colors.text_accent),
        })
    }

    /// The tunnel with its probe, or why there is none.
    pub(crate) fn render_space(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let frame = self.live().frame.clone()?;
        if let Some(problem) = frame.space_problem() {
            let problem = Label::new(problem.clone()).color(Color::Warning);
            return Some(div().p_4().child(problem).into_any_element());
        }
        let Some(space) = frame.space() else {
            // The next tunnel counts its shapes from the start.
            self.space.forget_shape();
            return None;
        };
        self.space.learn_shape(space);
        let native_canvas = match self.native_canvas(window, cx) {
            Ok(native_canvas) => native_canvas,
            Err(error) => return Some(canvas_error(error)),
        };
        let this = cx.entity();
        let mut input = div()
            .id("wind-tunnel")
            .debug_selector(|| "wind-tunnel".into())
            .absolute()
            .inset_0()
            // What is dragged has to reach the pane behind.
            .when(!cx.has_active_drag(), |input| input.occlude())
            .on_scroll(cx.listener(Self::handle_scroll))
            .on_pinch(cx.listener(Self::handle_pinch))
            .on_mouse_move(cx.listener(Self::handle_mouse_move))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::open_layer_menu));
        for button in [MouseButton::Left, MouseButton::Middle] {
            input = input
                .on_mouse_down(button, cx.listener(Self::handle_press))
                .on_mouse_up(
                    button,
                    cx.listener(|this, event: &MouseUpEvent, _, cx| {
                        this.handle_release(event.position, cx)
                    }),
                );
        }
        let border = cx.theme().colors().border;
        let small = |text: SharedString| Label::new(text).size(LabelSize::XSmall);
        let hint = space.state.clone().unwrap_or(HINT.into());
        let charts = space.charts.iter().enumerate().map(|(index, chart)| {
            let chart = Rc::new(chart.clone());
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .border_b_1()
                .border_color(border)
                .child(self.render_chart(FIRST_PROBE_CHART + index, chart, cx))
        });
        let charts: Vec<_> = charts.collect();
        let tunnel = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .child(native_canvas)
            // The canvas would keep the mouse from this view, so an element in
            // front of it takes all input.
            .child(
                input.child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, _, window, cx| {
                            this.update(cx, |this, cx| this.paint_space(bounds, window, cx))
                        },
                    )
                    .size_full(),
                ),
            )
            .child(
                div()
                    .absolute()
                    .top_2()
                    .left_2()
                    .px_2()
                    .py_0p5()
                    .elevation_2(cx)
                    .child(small(hint).color(Color::Muted)),
            )
            .child(render_legend(
                space.view,
                space.ends.clone(),
                None,
                space.note.clone(),
                cx,
            ));
        Some(
            h_flex()
                .w_full()
                .h(relative(0.55))
                .min_h(px(260.))
                .flex_none()
                .child(tunnel)
                .child(
                    v_flex()
                        .w(relative(0.32))
                        .h_full()
                        .flex_none()
                        .border_l_1()
                        .border_color(border)
                        .children(charts)
                        .child(
                            v_flex()
                                .flex_none()
                                .p_2()
                                .children(space.readings.iter().cloned().map(small)),
                        ),
                )
                .children(self.space.menu.as_ref().map(|(menu, position, _)| {
                    deferred(anchored().position(*position).child(menu.clone())).with_priority(1)
                }))
                .into_any_element(),
        )
    }
}
