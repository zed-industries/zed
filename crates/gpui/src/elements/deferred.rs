use crate::{
    AnyElement, App, Bounds, Element, GlobalElementId, InspectorElementId, IntoElement, LayoutId,
    Pixels, Window,
};

/// Builds a `Deferred` element, which delays the layout and paint of its child.
pub fn deferred(child: impl IntoElement) -> Deferred {
    Deferred {
        child: Some(child.into_any_element()),
        priority: 0,
    }
}

/// An element which delays the painting of its child until after all of
/// its ancestors, while keeping its layout as part of the current element tree.
pub struct Deferred {
    child: Option<AnyElement>,
    priority: usize,
}

impl Deferred {
    /// Sets the `priority` value of the `deferred` element, which
    /// determines the drawing order relative to other deferred elements,
    /// with higher values being drawn on top.
    pub fn with_priority(mut self, priority: usize) -> Self {
        self.priority = priority;
        self
    }
}

impl Element for Deferred {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<crate::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let layout_id = self.child.as_mut().unwrap().request_layout(window, cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let child = self.child.take().unwrap();
        let element_offset = window.element_offset();
        window.defer_draw(child, element_offset, self.priority, None)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }
}

impl Deferred {
    /// Sets a priority for the element. A higher priority conceptually means painting the element
    /// on top of deferred draws with a lower priority (i.e. closer to the viewer).
    pub fn priority(mut self, priority: usize) -> Self {
        self.priority = priority;
        self
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use crate::{
        AvailableSpace, Bounds, ContentMask, Context, Entity, Modifiers, MouseButton,
        StyleRefinement, TestAppContext, Window, anchored, canvas, deferred, div, point,
        prelude::*, px, size,
    };

    struct SubscriptionLeaf {
        value: usize,
        output: Rc<Cell<usize>>,
    }

    struct SubscriptionPanel {
        leaf: Entity<SubscriptionLeaf>,
        deferred_child: bool,
        renders: Rc<Cell<usize>>,
    }

    impl Render for SubscriptionPanel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            let leaf = self.leaf.clone();
            let child = crate::canvas(
                |_, _, _| {},
                move |_, _, _, cx| {
                    let leaf = leaf.read(cx);
                    leaf.output.set(leaf.value);
                },
            )
            .size(px(50.));
            if self.deferred_child {
                deferred(child).into_any_element()
            } else {
                child.into_any_element()
            }
        }
    }

    struct SubscriptionRoot {
        panel: Entity<SubscriptionPanel>,
        deferred_panel: bool,
        renders: Rc<Cell<usize>>,
    }

    impl Render for SubscriptionRoot {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            let panel = self
                .panel
                .clone()
                .cached(StyleRefinement::default().size(px(100.)));
            if self.deferred_panel {
                deferred(panel).into_any_element()
            } else {
                panel.into_any_element()
            }
        }
    }

    #[gpui::test]
    fn test_cached_reuse_keeps_entity_subscriptions(cx: &mut TestAppContext) {
        for deferred_child in [true, false] {
            for deferred_panel in [false, true] {
                let output = Rc::new(Cell::new(0));
                let renders = Rc::new(Cell::new(0));
                let root_renders = Rc::new(Cell::new(0));
                let leaf = cx.new(|_| SubscriptionLeaf {
                    value: 1,
                    output: output.clone(),
                });
                let panel = cx.new(|_| SubscriptionPanel {
                    leaf: leaf.clone(),
                    deferred_child,
                    renders: renders.clone(),
                });
                let window = cx.open_window(size(px(800.), px(600.)), |_, _| SubscriptionRoot {
                    panel,
                    deferred_panel,
                    renders: root_renders.clone(),
                });
                cx.run_until_parked();
                assert_eq!(output.get(), 1);
                let initial_renders = renders.get();
                for _ in 0..2 {
                    window
                        .update(cx, |_, _, cx| cx.notify())
                        .expect("notify root");
                    cx.run_until_parked();
                    assert_eq!(
                        renders.get(),
                        initial_renders,
                        "panel should reuse its cache"
                    );
                }

                let renders_before_notify = root_renders.get();
                leaf.update(cx, |leaf, cx| {
                    leaf.value = 2;
                    cx.notify();
                });
                cx.run_until_parked();
                let context =
                    format!("deferred child {deferred_child}, deferred panel {deferred_panel}");
                assert!(
                    root_renders.get() > renders_before_notify,
                    "leaf notification should redraw: {context}"
                );
                // A plain entity read has no dispatch-tree path to invalidate the
                // cached panel, so refresh to run the paint callback again.
                window
                    .update(cx, |_, window, _| window.refresh())
                    .expect("refresh canvas");
                cx.run_until_parked();
                assert_eq!(output.get(), 2, "{context}");
            }
        }
    }

    /// A stand-in for a dock panel hosting a popover (deferred draw) whose
    /// content opens another popover (a deferred draw created while
    /// prepainting the first one's content).
    struct PanelView;

    impl Render for PanelView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().key_context("Panel").size_full().child(
                deferred(
                    anchored().position(point(px(10.), px(10.))).child(
                        div().key_context("Popover").w(px(200.)).h(px(200.)).child(
                            deferred(
                                anchored().position(point(px(30.), px(30.))).child(
                                    div()
                                        .key_context("NestedMenu")
                                        .debug_selector(|| "NESTED_MENU".into())
                                        .w(px(50.))
                                        .h(px(50.)),
                                ),
                            )
                            .with_priority(2),
                        ),
                    ),
                )
                .with_priority(1),
            )
        }
    }

    struct RootView {
        panel: Entity<PanelView>,
    }

    impl Render for RootView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().key_context("Root").size_full().child(
                self.panel
                    .clone()
                    .cached(StyleRefinement::default().size_full()),
            )
        }
    }

    /// Regression test for a crash with nested deferred draws (e.g. a popover
    /// menu inside a popover hosted by a cached dock panel). Prepaint indices
    /// recorded during the deferred draw rounds must index the same
    /// `deferred_draws` vector that `reuse_prepaint` slices on the next frame;
    /// previously they were measured against a transient per-round vector, so
    /// reusing the panel's subtree grafted the wrong deferred draws and
    /// panicked in the dispatch tree.
    #[gpui::test]
    fn test_nested_deferred_draws_with_reused_views(cx: &mut TestAppContext) {
        let window = cx.open_window(size(px(800.), px(600.)), |_, cx| {
            let panel = cx.new(|_| PanelView);
            RootView { panel }
        });
        cx.run_until_parked();

        let menu_bounds = window
            .update(cx, |_, window, _| {
                window
                    .rendered_frame
                    .debug_bounds
                    .get("NESTED_MENU")
                    .copied()
            })
            .unwrap()
            .expect("NESTED_MENU debug bounds not found");
        assert_eq!(menu_bounds.size, size(px(50.), px(50.)));

        // Re-render only the root view; the panel is cached, so its subtree -
        // including both deferred draw records - is reused from the previous
        // frame.
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.run_until_parked();

        // Reuse the subtree a second time, exercising ranges that were
        // themselves recorded during a reused frame.
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.run_until_parked();

        // Re-render the panel itself again to prove the popovers still draw.
        window
            .update(cx, |root, _, cx| {
                root.panel.update(cx, |_, cx| cx.notify());
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |_, window, _| {
                assert_eq!(window.rendered_frame.deferred_draws.len(), 2);
                assert!(
                    window
                        .rendered_frame
                        .debug_bounds
                        .contains_key("NESTED_MENU")
                );
            })
            .unwrap();
    }

    struct MaskedOverlayView(Rc<Cell<usize>>);

    impl Render for MaskedOverlayView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let clicks = self.0.clone();
            let on_click = move |_: &_, _: &mut _, _: &mut _| clicks.set(clicks.get() + 1);
            let overlay = |bounds: Bounds<_>, window: &mut Window, cx: &mut _| {
                let mut overlay = div().size(px(200.)).occlude().into_any_element();
                overlay.layout_as_root(AvailableSpace::min_size(), window, cx);
                let mask = ContentMask {
                    bounds: Bounds::new(bounds.origin, size(px(100.), px(200.))),
                };
                window.defer_draw(overlay, bounds.origin, 1, Some(mask));
            };
            div()
                .size_full()
                .child(
                    div()
                        .absolute()
                        .size(px(200.))
                        .on_mouse_down(MouseButton::Left, on_click),
                )
                .child(canvas(overlay, |_, _, _, _| {}).size_full())
        }
    }

    #[gpui::test]
    fn test_deferred_content_mask_clips_hitboxes(cx: &mut TestAppContext) {
        let clicks = Rc::new(Cell::new(0));
        let (_, cx) = cx.add_window_view({
            let clicks = clicks.clone();
            |_, _| MaskedOverlayView(clicks)
        });
        cx.run_until_parked();

        cx.simulate_click(point(px(50.), px(50.)), Modifiers::none());
        assert_eq!(clicks.get(), 0, "the visible overlay should block clicks");

        cx.simulate_click(point(px(150.), px(50.)), Modifiers::none());
        assert_eq!(clicks.get(), 1, "the clipped area should not block clicks");
    }

    struct DeferredCachedChild {
        renders: Rc<Cell<usize>>,
    }

    impl Render for DeferredCachedChild {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            div().size(px(100.)).child("child")
        }
    }

    /// A cached view that draws `child`, itself cached, in a popover.
    struct DeferredCachedParent {
        child: Entity<DeferredCachedChild>,
    }

    impl Render for DeferredCachedParent {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(deferred(
                anchored().child(
                    div().size(px(100.)).child(
                        self.child
                            .clone()
                            .cached(StyleRefinement::default().size_full()),
                    ),
                ),
            ))
        }
    }

    struct DeferredCachedRoot {
        parent: Entity<DeferredCachedParent>,
        child: Entity<DeferredCachedChild>,
        parent_cached: bool,
        ticks: usize,
    }

    impl Render for DeferredCachedRoot {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let content = if self.parent_cached {
                self.parent
                    .clone()
                    .cached(StyleRefinement::default().size_full())
                    .into_any_element()
            } else {
                div()
                    .size_full()
                    .child(deferred(
                        anchored().child(
                            div().size(px(100.)).child(
                                self.child
                                    .clone()
                                    .cached(StyleRefinement::default().size_full()),
                            ),
                        ),
                    ))
                    .into_any_element()
            };
            div()
                .size_full()
                .child(format!("tick {}", self.ticks))
                .child(content)
        }
    }

    /// A cached view drawn in a deferred element of a cached parent is built
    /// again with its parent, as it would be outside a deferred draw. Its
    /// recorded ranges went stale on the frames its parent was reused, and
    /// replaying them panicked in `LineLayoutCache::reuse_layouts` or
    /// `Scene::replay`.
    #[gpui::test]
    fn test_cached_view_in_deferred_draw_rebuilds_with_reused_parent(cx: &mut TestAppContext) {
        let renders = Rc::new(Cell::new(0));
        let (root, cx) = cx.add_window_view(|_, cx| {
            let child = cx.new(|_| DeferredCachedChild {
                renders: renders.clone(),
            });
            let parent = cx.new(|_| DeferredCachedParent {
                child: child.clone(),
            });
            DeferredCachedRoot {
                parent,
                child,
                parent_cached: true,
                ticks: 0,
            }
        });
        let (parent, child) = cx.update(|_, cx| {
            let root = root.read(cx);
            (root.parent.clone(), root.child.clone())
        });
        let draw =
            |cx: &mut crate::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear(cx));
        let tick = |cx: &mut crate::VisualTestContext| {
            cx.update(|_, cx| {
                root.update(cx, |root, cx| {
                    root.ticks += 1;
                    cx.notify();
                })
            });
            draw(cx);
        };
        draw(cx);

        for round in 0..3 {
            // The parent, and with it its deferred draw, is reused.
            tick(cx);
            let before = renders.get();
            cx.update(|_, cx| parent.update(cx, |_, cx| cx.notify()));
            draw(cx);
            assert_eq!(
                renders.get(),
                before + 1,
                "round {round}: the child is built again with its parent"
            );

            tick(cx);
            let before = renders.get();
            cx.update(|_, cx| child.update(cx, |_, cx| cx.notify()));
            draw(cx);
            assert_eq!(
                renders.get(),
                before + 1,
                "round {round}: the child changed"
            );
        }

        // Deferred under a view that is not cached, the child keeps its cache.
        cx.update(|_, cx| {
            root.update(cx, |root, cx| {
                root.parent_cached = false;
                cx.notify();
            })
        });
        draw(cx);
        let before = renders.get();
        for _ in 0..3 {
            tick(cx);
        }
        assert_eq!(renders.get(), before, "an unchanged child reuses its cache");
    }
}
