use std::{marker::PhantomData, rc::Rc, sync::Arc};

use anyhow::Result;
use engineering_engine::DesignDocument;
use engineering_workbench::{
    Applied as _, Chart, ChartCursor, ChartEvent, ChartHold, Design, DesignEvent, Discipline, Live,
    LiveCanvas, LiveFrame as _, MenuChoice, Tool, ToolButton, WorkbenchCanvas, ZoomIn, ZoomOut,
    render_chart,
};
use gpui::{Entity, FocusHandle, MouseButton, RenderImage, Subscription, Window, canvas, deferred};
use serde_json::{Map, Value, json};
use ui::prelude::*;

use crate::{
    Export, OptimiseController, Study, ToggleRunning, TransferDesign,
    export::Preview,
    frame::StudyFrame,
    optimise::Search,
    space_view::{SpaceView, ZOOM_STEP},
};

/// Charts smaller than this cannot be read, so the rest scrolls.
const SMALLEST_CHART: Pixels = px(170.);

#[derive(Clone, Debug)]
struct Drag {
    command: &'static str,
    arguments: Value,
    is_first: bool,
}

pub struct StudyCanvas<S> {
    pub(crate) focus_handle: FocusHandle,
    pub(crate) live: Live<StudyFrame>,
    pub(crate) space: SpaceView,
    /// The charts of a revision. They stay the same while the fluid flows.
    charts: (u64, Vec<Rc<Chart>>),
    cursor: Option<ChartCursor>,
    /// The picture of the flow, and the frame that it shows.
    flow: Option<(Arc<StudyFrame>, Arc<RenderImage>)>,
    pub(crate) preview: Option<Preview>,
    pub(crate) search: Option<Search>,
    /// The handle of a chart that a person drags.
    hold: Option<ChartHold>,
    /// The newest place of what is dragged. It waits until the engine is done with
    /// the last one.
    next_drag: Option<Drag>,
    is_dragging: bool,
    /// Whether a move of this drag was sent, so that all are one step to undo.
    is_drag_known: bool,
    _design_events: Subscription,
    study: PhantomData<S>,
}

impl<S: Study> LiveCanvas for StudyCanvas<S> {
    type Frame = StudyFrame;

    fn live(&self) -> &Live<StudyFrame> {
        &self.live
    }

    fn live_mut(&mut self) -> &mut Live<StudyFrame> {
        &mut self.live
    }

    fn frame_arguments(&mut self, _: &mut Context<Self>) -> Map<String, Value> {
        let known = self.space.known_shape();
        Map::from_iter(known.map(|id| ("known_shape".to_owned(), json!(id))))
    }

    fn has_inputs(&self) -> bool {
        false
    }
}

impl<S: Study> StudyCanvas<S> {
    fn handle_design_event(&mut self, _: Entity<Design>, _: &DesignEvent, cx: &mut Context<Self>) {
        if !self.live.design.read(cx).is_ready(cx) {
            // A new process knows nothing of what was sent to the last one.
            self.live.forget_requests();
            self.preview = None;
            self.search = None;
            self.hold = None;
            self.next_drag = None;
            self.is_dragging = false;
            self.space.forget_shape();
            self.charts = (0, Vec::new());
        }
    }

    fn toggle_running(&mut self, _: &ToggleRunning, _: &mut Window, cx: &mut Context<Self>) {
        if self.live.frame.as_ref().is_some_and(|frame| frame.can_run) {
            self.send("run", json!({ "is_on": !self.live.is_running() }), cx);
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if self.preview.is_some() {
            self.close_preview(cx);
        }
        self.close_search(cx);
    }

    fn handle_chart_event(&mut self, event: ChartEvent, cx: &mut Context<Self>) {
        match event {
            ChartEvent::Point(cursor) if self.cursor == cursor => return,
            ChartEvent::Point(cursor) => self.cursor = cursor,
            ChartEvent::Hold(hold) => self.hold = Some(hold),
            ChartEvent::Release => {
                self.hold = None;
                self.is_drag_known = false;
            }
            ChartEvent::Drag(to) => {
                let Some(hold) = &self.hold else {
                    return;
                };
                let arguments = json!({ "chart": hold.chart, "handle": hold.handle, "to": to });
                let is_first = !std::mem::replace(&mut self.is_drag_known, true);
                self.drag("drag", arguments, is_first, cx);
            }
        }
        cx.notify();
    }

    /// Moves something with the hand. All moves of one drag are one step to undo.
    pub(crate) fn drag(
        &mut self,
        command: &'static str,
        arguments: Value,
        is_first: bool,
        cx: &mut Context<Self>,
    ) {
        // The start of a drag must not be lost when a later move replaces it.
        let is_first = is_first || self.next_drag.as_ref().is_some_and(|drag| drag.is_first);
        self.next_drag = Some(Drag {
            command,
            arguments,
            is_first,
        });
        self.send_drag(cx);
    }

    fn send_drag(&mut self, cx: &mut Context<Self>) {
        if self.is_dragging {
            return;
        }
        let Some(drag) = self.next_drag.take() else {
            return;
        };
        self.is_dragging = true;
        let mut arguments = drag.arguments;
        arguments["is_first"] = drag.is_first.into();
        let design = self.live.design.clone();
        let dragged = design.update(cx, |design, cx| design.change(drag.command, arguments, cx));
        cx.spawn(async move |this, cx| {
            dragged.await;
            let next = this.update(cx, |this, cx| {
                this.is_dragging = false;
                this.send_drag(cx);
            });
            if let Err(error) = next {
                log::debug!("the study closed during a drag: {error}");
            }
        })
        .detach();
    }

    fn choice(
        label: impl Into<SharedString>,
        cx: &Context<Self>,
        choose: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> MenuChoice {
        let this = cx.weak_entity();
        MenuChoice::new(label, move |_, cx| {
            if let Err(error) = this.update(cx, |this, cx| choose(this, cx)) {
                log::debug!("the study closed before the choice: {error}");
            }
        })
    }

    /// A menu whose choices change the design.
    fn menu(
        &self,
        id: &'static str,
        label: &'static str,
        choices: impl Iterator<Item = (SharedString, Option<bool>, &'static str, Value)>,
        cx: &Context<Self>,
    ) -> Tool {
        let choices = choices.map(|(label, is_on, command, arguments)| {
            let choice = Self::choice(label, cx, move |this, cx| {
                this.change(command, arguments.clone(), cx)
            });
            match is_on {
                Some(is_on) => choice.on(is_on),
                None => choice,
            }
        });
        Tool::Menu {
            id,
            label: label.into(),
            choices: choices.collect(),
        }
    }

    /// The picture of the newest frame. The last one leaves the memory of the
    /// graphics card.
    fn flow_image(&mut self, window: &mut Window) -> Option<(Arc<StudyFrame>, Arc<RenderImage>)> {
        let frame = self.live.frame.clone()?;
        let flow = frame.flow()?;
        let is_new = self
            .flow
            .as_ref()
            .is_none_or(|(shown, _)| !Arc::ptr_eq(shown, &frame));
        if is_new {
            match flow.image() {
                Ok(image) => {
                    let last = self.flow.replace((frame, image));
                    if let Some((_, last)) = last
                        && let Err(error) = window.drop_image(last)
                    {
                        log::debug!("a picture of the flow stays in memory: {error:#}");
                    }
                }
                Err(error) => log::error!("{error:#}"),
            }
        }
        self.flow.clone()
    }

    fn render_flow(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<S>> {
        let frame = self.live.frame.as_ref()?;
        let flow = frame.flow()?;
        let this = cx.entity();
        let picture = canvas(
            |_, _, _| {},
            move |bounds, _, window, cx| {
                let shown = this.update(cx, |this, _| this.flow_image(window));
                if let Some((frame, image)) = shown
                    && let Some(flow) = frame.flow()
                {
                    flow.paint(image, bounds, window, cx);
                }
            },
        );
        Some(
            div()
                .debug_selector(|| "wind-tunnel".into())
                .relative()
                .w_full()
                .h(relative(0.45))
                .min_h(px(180.))
                .flex_none()
                .child(picture.size_full())
                .child(flow.render_legend(cx)),
        )
    }

    pub(crate) fn render_chart(
        &self,
        index: usize,
        chart: Rc<Chart>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let this = cx.weak_entity();
        let on_event = move |event: ChartEvent, cx: &mut App| {
            let told = this.update(cx, |this, cx| this.handle_chart_event(event, cx));
            if let Err(error) = told {
                log::debug!("the study closed under the mouse: {error}");
            }
        };
        let hold = self.hold.as_ref();
        render_chart(index, chart, self.cursor, hold, on_event, cx)
    }

    fn render_charts(&self, cx: &mut Context<Self>) -> impl IntoElement + use<S> {
        let border = cx.theme().colors().border;
        let charts = self.charts.1.iter().enumerate().map(|(index, chart)| {
            let chart = self.render_chart(index, chart.clone(), cx);
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .border_t_1()
                .when(index % 2 == 1, |chart| chart.border_l_1())
                .border_color(border)
                .child(chart)
                .into_any_element()
        });
        let mut charts = charts.collect::<Vec<_>>().into_iter();
        let mut rows = v_flex().w_full().flex_1();
        if charts.len() == 0 && self.live.frame.is_some() {
            let hint = "Choose what to see under Layout or Plots in the toolbar.";
            rows = rows.p_4().child(Label::new(hint).color(Color::Muted));
        }
        while let Some(first) = charts.next() {
            rows = rows.child(
                h_flex()
                    .w_full()
                    .flex_1()
                    .min_h(SMALLEST_CHART)
                    .child(first)
                    .children(charts.next()),
            );
        }
        rows
    }
}

impl<S: Study> WorkbenchCanvas for StudyCanvas<S> {
    /// The canvas asks for its frames itself.
    type Scene = ();

    const DISCIPLINE: Discipline = S::DISCIPLINE;
    const NAME: &'static str = S::NAME;
    const PANEL_TITLE: &'static str = S::PANEL_TITLE;

    fn new(design: Entity<Design>, focus_handle: FocusHandle, cx: &mut Context<Self>) -> Self {
        let design_events = cx.subscribe(&design, Self::handle_design_event);
        Self {
            focus_handle,
            live: Live::new(design),
            space: SpaceView::default(),
            charts: (0, Vec::new()),
            cursor: None,
            flow: None,
            preview: None,
            search: None,
            hold: None,
            next_drag: None,
            is_dragging: false,
            is_drag_known: false,
            _design_events: design_events,
            study: PhantomData,
        }
    }

    fn read_scene(_: &[u8]) -> Result<()> {
        Ok(())
    }

    fn scene_arguments(_: &DesignDocument) -> Value {
        Value::Null
    }

    fn show_scene(&mut self, _: Arc<()>, cx: &mut Context<Self>) {
        self.refresh_frame(cx);
        self.refresh_export(cx);
        self.refresh_search(cx);
        cx.notify();
    }

    fn register_actions(canvas: &Entity<Self>, view: Div, window: &Window) -> Div {
        view.on_action(window.listener_for(canvas, Self::toggle_running))
            .on_action(window.listener_for(canvas, Self::toggle_export))
            .on_action(window.listener_for(canvas, Self::toggle_transfer))
            .on_action(window.listener_for(canvas, Self::toggle_search))
            .on_action(window.listener_for(canvas, Self::cancel))
            .on_action(window.listener_for(canvas, |this, _: &ZoomIn, _, cx| {
                this.zoom_by(ZOOM_STEP, cx)
            }))
            .on_action(window.listener_for(canvas, |this, _: &ZoomOut, _, cx| {
                this.zoom_by(1. / ZOOM_STEP, cx)
            }))
            .on_action(window.listener_for(canvas, Self::zoom_to_fit))
    }

    fn tools(&self, cx: &Context<Self>) -> Vec<Tool> {
        let mut tools = Vec::new();
        if self.live.frame.as_ref().is_some_and(|frame| frame.can_run) {
            let (icon, label) = if self.live.is_running() {
                (IconName::DebugPause, "Pause")
            } else {
                (IconName::PlayFilled, "Run")
            };
            tools.push(Tool::Button(ToolButton::new(
                "run",
                icon,
                label,
                ToggleRunning,
            )));
            tools.push(Tool::Separator);
        }
        if !S::TUNINGS.is_empty() {
            let choices = S::TUNINGS.iter().map(|(label, style)| {
                let arguments = json!({ "style": style });
                (SharedString::from(*label), None, "tune", arguments)
            });
            tools.push(self.menu("tune", "Tune", choices, cx));
        }
        if let Some(frame) = &self.live.frame {
            if !frame.blocks().is_empty() {
                let choices = frame.blocks().iter().map(|(id, name)| {
                    let arguments = json!({ "id": id });
                    (name.clone(), None, "add_block", arguments)
                });
                tools.push(self.menu("add-block", "Add Block", choices, cx));
            }
            if S::CAN_OPTIMISE {
                tools.push(Tool::Button(
                    ToolButton::new(
                        "optimise",
                        IconName::Sparkle,
                        "Optimise Controller…",
                        OptimiseController,
                    )
                    .active(self.search.is_some()),
                ));
                tools.push(Tool::Separator);
            }
            let layouts = frame.layouts.iter().enumerate().map(|(index, name)| {
                let arguments = json!({ "index": index });
                (name.clone(), None, "show_layout", arguments)
            });
            tools.push(self.menu("layout", "Layout", layouts, cx));
            let plots = frame.plots.iter().map(|plot| {
                let arguments = json!({ "id": plot.id, "is_on": !plot.is_shown });
                let name = plot.name.clone();
                (name, Some(plot.is_shown), "show_plot", arguments)
            });
            tools.push(self.menu("plots", "Plots", plots, cx));
            let tables = frame.plots.iter().filter(|plot| plot.is_shown).map(|plot| {
                let id = plot.id.clone();
                Self::choice(format!("{}…", plot.name), cx, move |this, cx| {
                    this.choose_table(id.clone(), cx)
                })
            });
            tools.push(Tool::Menu {
                id: "tables",
                label: "Save Table".into(),
                choices: tables.collect(),
            });
            if S::HAS_AEROFOIL {
                tools.push(Tool::Separator);
                tools.push(Tool::Menu {
                    id: "compare",
                    label: "Compare".into(),
                    choices: vec![
                        Self::choice("With This Design as It Is Now", cx, |this, cx| {
                            this.change("compare", json!({ "name": "Before" }), cx)
                        }),
                        Self::choice("With Another File…", cx, |this, cx| {
                            this.choose_file("compare", cx)
                        }),
                        Self::choice("Stop Comparing", cx, |this, cx| {
                            this.change("stop_comparing", json!({}), cx)
                        }),
                    ],
                });
                tools.push(Tool::Menu {
                    id: "aerofoil",
                    label: "Aerofoil".into(),
                    choices: vec![Self::choice("Import from a File…", cx, |this, cx| {
                        this.choose_file("import_aerofoil", cx)
                    })],
                });
            }
            tools.push(Tool::Separator);
        }
        let label = format!("{}…", S::EXPORT_LABEL);
        tools.push(Tool::Button(
            ToolButton::new("export", IconName::ForwardArrow, label, Export)
                .active(self.preview.as_ref().is_some_and(|it| !it.is_transfer)),
        ));
        if let Some(transfer) = S::TRANSFER {
            let label = format!("{}…", transfer.label);
            tools.push(Tool::Button(
                ToolButton::new("transfer", IconName::ArrowRightLeft, label, TransferDesign)
                    .active(self.preview.as_ref().is_some_and(|it| it.is_transfer)),
            ));
        }
        tools
    }

    fn end_tools(&self, cx: &Context<Self>) -> Vec<Tool> {
        let Some(frame) = self.live.frame.as_ref().filter(|_| S::HAS_AEROFOIL) else {
            return Vec::new();
        };
        let is_space = frame.space().is_some() || frame.space_problem().is_some();
        let choice = |label, is_on: bool| {
            let choice = Self::choice(label, cx, move |this, cx| {
                this.change("show_space", json!({ "is_on": is_on }), cx)
            });
            choice.on(is_space == is_on)
        };
        vec![Tool::Switch {
            id: "tunnel-switch",
            choices: vec![choice("2D", false), choice("3D", true)],
        }]
    }

    fn render_panel(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(frame) = self.live.frame.clone() else {
            return div().into_any_element();
        };
        let small = |text: SharedString| Label::new(text).size(LabelSize::Small);
        let warnings = frame.warnings.iter().cloned();
        let sections = frame.sections.iter().enumerate().map(|(index, section)| {
            // The rows of all sections start at zero, so they need their own
            // names.
            v_flex()
                .id(("section", section.index))
                .w_full()
                .gap_2()
                .when(index > 0, |section| {
                    section.child(ui::Divider::horizontal())
                })
                .child(self.render_part(section, cx))
        });
        let sections: Vec<_> = sections.collect();
        v_flex()
            .w_full()
            .gap_2()
            .children(warnings.map(|warning| small(warning).color(Color::Warning)))
            .children(sections)
            .children(self.render_sliders(cx))
            .into_any_element()
    }

    fn is_typing(&self, _: &App) -> bool {
        self.live.editing.is_some() || self.preview.as_ref().is_some_and(Preview::is_typing)
    }
}

impl<S: Study> Render for StudyCanvas<S> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let space = self.render_space(window, cx);
        if let Some(frame) = &self.live.frame
            && self.charts.0 != frame.revision()
        {
            self.charts = (frame.revision(), frame.shared_charts());
        }
        let this = cx.entity();
        // Paints nothing, but it knows when the tab is shown.
        let clock = canvas(
            |_, _, _| {},
            move |bounds, _, _, cx| this.update(cx, |this, cx| this.prepare_paint(bounds, cx)),
        );
        let card = self.render_export(cx).or_else(|| self.render_search(cx));
        let card = card
            .map(|card| deferred(div().absolute().top_2().right_2().child(card)).with_priority(1));
        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(clock.absolute().size_full())
            .child(
                // The 3D tunnel lies beneath the interface, so it cannot scroll.
                v_flex().size_full().children(space).child(
                    v_flex()
                        .id("study")
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| window.focus(&this.focus_handle, cx)),
                        )
                        .children(self.render_flow(cx))
                        .child(self.render_charts(cx)),
                ),
            )
            .children(card)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        time::Duration,
    };

    use collections::HashSet;
    use engineering_engine::{
        EngineAdapter as _,
        simulator::{
            CIRCUITS, CONTROLLERS, HEAT_ESTIMATES, MECHANISMS, PROPELLERS, Program, Simulator,
            WINGS,
        },
        solidcraft::SolidCraft,
    };
    use engineering_workbench::{PartValue, Undo, ValueKind, WorkbenchView};
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use project::{
        Project,
        trusted_worktrees::{self, PathTrust, TrustedWorktrees},
    };
    use workspace::{Item as _, MultiWorkspace, WorkbenchKind, item::SaveOptions};

    use super::*;
    use crate::{Control, Heat, Propeller, Wing};

    struct TestStudy<'a, S: Study> {
        folder: tempfile::TempDir,
        file: PathBuf,
        project: Entity<Project>,
        view: Entity<WorkbenchView<StudyCanvas<S>>>,
        canvas: Entity<StudyCanvas<S>>,
        cx: &'a mut VisualTestContext,
    }

    fn value<'a>(frame: &'a StudyFrame, section: usize, name: &str) -> &'a PartValue {
        let values = frame.sections[section].values.iter();
        let mut named = values.filter(|value| value.name == name);
        named.next().unwrap_or_else(|| panic!("no {name}"))
    }

    fn has_text(frame: &StudyFrame, section: usize, name: &str, expected: &str) -> bool {
        let mut values = frame.sections[section].values.iter();
        values.any(|value| {
            let is_same = matches!(&value.kind, ValueKind::Text { text } if text == expected);
            value.name == name && is_same
        })
    }

    fn has(name: &str) -> bool {
        let is_set = std::env::var_os(name).is_some();
        if !is_set {
            eprintln!("skipped: {name} is not set");
        }
        is_set
    }

    impl<S: Study> TestStudy<'_, S> {
        fn wait_for(&mut self, what: &str, is_reached: impl Fn(&StudyCanvas<S>) -> bool) {
            for _ in 0..500 {
                self.cx.run_until_parked();
                if self
                    .canvas
                    .read_with(self.cx, |canvas, _| is_reached(canvas))
                {
                    return;
                }
                // The engine is a real process, so the test clock cannot stand in.
                std::thread::sleep(Duration::from_millis(20));
            }
            self.canvas.read_with(self.cx, |canvas, cx| {
                let error = canvas.live.design.read(cx).error();
                panic!("waited in vain until {what}: {error:?}");
            });
        }

        fn wait_until(&mut self, what: &str, is_expected: impl Fn(&StudyFrame) -> bool) {
            self.wait_for(what, |canvas| {
                canvas.live.frame.as_deref().is_some_and(&is_expected)
            });
        }

        fn act(&mut self, action: impl gpui::Action) {
            let focus = self
                .canvas
                .read_with(self.cx, |canvas, _| canvas.focus_handle.clone());
            self.cx.update(|window, cx| window.focus(&focus, cx));
            self.cx.run_until_parked();
            self.cx.dispatch_action(action);
        }

        fn type_into(&mut self, field: String, text: &str) {
            self.cx.run_until_parked();
            let field: &'static str = Box::leak(field.into_boxed_str());
            let bounds = self.cx.debug_bounds(field);
            let bounds = bounds.unwrap_or_else(|| panic!("no {field}"));
            self.cx
                .simulate_click(bounds.center(), Modifiers::default());
            self.cx.simulate_input(text);
            self.cx.dispatch_action(menu::Confirm);
        }

        fn change(&mut self, command: &str, arguments: Value) {
            self.canvas.update(self.cx, |canvas, cx| {
                canvas.change(command, arguments, cx);
            });
        }

        fn set(&mut self, section: usize, name: &str, text: &str) {
            let row = self.canvas.read_with(self.cx, |canvas, _| {
                value(canvas.live.frame.as_ref().unwrap(), section, name).row
            });
            let arguments = json!({ "part": section, "row": row, "text": text });
            self.change("set_value", arguments);
        }

        fn wait_for_export(&mut self) {
            self.wait_for("the export is shown", |canvas| {
                let preview = canvas.preview.as_ref();
                preview.is_some_and(|preview| matches!(preview.made, Some(Ok(_))))
            });
        }

        async fn create(&mut self, name: &str) -> Vec<PathBuf> {
            let path = self.root().join(name);
            let created = self
                .canvas
                .update(self.cx, |canvas, cx| canvas.create_at(path, cx));
            let created = created.await.unwrap();
            self.canvas.read_with(self.cx, |canvas, _| {
                assert!(canvas.preview.is_none());
            });
            created
        }

        fn root(&self) -> PathBuf {
            self.folder.path().canonicalize().unwrap()
        }

        async fn save(&mut self) {
            let project = self.project.clone();
            let saved = self.view.update_in(self.cx, |view, window, cx| {
                view.save(SaveOptions::default(), project, window, cx)
            });
            saved.await.unwrap();
            self.cx.run_until_parked();
            self.canvas.read_with(self.cx, |canvas, cx| {
                assert!(!canvas.live.design.read(cx).is_dirty(cx));
            });
        }
    }

    async fn open_study<'a, S: Study>(
        program: &'static Program,
        name: &str,
        cx: &'a mut TestAppContext,
    ) -> Option<TestStudy<'a, S>> {
        if !has("ZEE_STUDIES") {
            return None;
        }
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            trusted_worktrees::init(Default::default(), cx);
        });
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let file = root.join(name);
        program.create_design(&file).unwrap();
        let file_system = fs::RealFs::new(None, cx.executor());
        let project = Project::test_with_worktree_trust(file_system, [root.as_path()], cx).await;
        let path = project.read_with(cx, |project, cx| {
            project.project_path_for_absolute_path(&file, cx).unwrap()
        });
        cx.update(|cx| {
            let store = project.read(cx).worktree_store();
            let trust = TrustedWorktrees::try_get_global(cx).unwrap();
            trust.update(cx, |trust, cx| {
                let worktree = PathTrust::Worktree(path.worktree_id);
                trust.trust(&store, HashSet::from_iter([worktree]), cx);
            });
        });
        let (windows, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        cx.simulate_resize(gpui::size(px(1400.), px(1400.)));
        let workspace = windows.read_with(cx, |windows, _| windows.workspace().clone());
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let view = cx.new(|cx| WorkbenchView::new(project.clone(), file.clone(), path, cx));
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        });
        let canvas = view.read_with(cx, |view, _| view.canvas().clone());
        let mut study = TestStudy {
            folder,
            file,
            project,
            view,
            canvas,
            cx,
        };
        study.wait_until("the study is shown", |frame| !frame.charts.is_empty());
        Some(study)
    }

    /// Whether another engine opens what was created.
    async fn opens(program: &'static Program, variable: &str, file: &Path, cx: &TestAppContext) {
        let executable = std::env::var_os(variable).unwrap().into();
        let copies = file.with_extension("copies");
        let simulator = Simulator::new(program, executable, file.to_path_buf(), copies);
        let connection = simulator.connect(&cx.executor()).unwrap();
        simulator.open(&connection, file).await.unwrap();
    }

    #[gpui::test]
    async fn test_designs_tunes_and_exports_a_controller(cx: &mut TestAppContext) {
        let app = cx.clone();
        let Some(mut study) = open_study::<Control>(&CONTROLLERS, "arm.control", cx).await else {
            return;
        };
        study.type_into("part-1-value-2".into(), "7");
        study.wait_until("the gain is typed", |frame| {
            has_text(frame, 1, "Proportional", "7")
        });
        study.change("tune", json!({ "style": "calm" }));
        study.wait_until("it is tuned", |frame| {
            !has_text(frame, 1, "Proportional", "7")
        });
        study.act(Undo);
        study.wait_until("the gain is back", |frame| {
            has_text(frame, 1, "Proportional", "7")
        });
        study.change("tune", json!({ "style": "balanced" }));
        study.save().await;

        study.act(Export);
        study.wait_for_export();
        assert!(study.cx.debug_bounds("export-mechanism").is_some());
        let files = study.create("arm_control").await;
        assert!(!files.is_empty() && files.iter().all(|file| file.is_file()));
        // A name that is taken stops all files.
        study.act(Export);
        study.wait_for_export();
        let path = study.root().join("arm_control");
        let again = study
            .canvas
            .update(study.cx, |canvas, cx| canvas.create_at(path, cx));
        assert!(again.await.is_err());

        if has("ZEE_CIRCUITJS") {
            study.canvas.update(study.cx, |canvas, cx| {
                canvas.choose_format("circuit".into(), cx);
            });
            study.wait_for_export();
            study.canvas.read_with(study.cx, |canvas, _| {
                assert_eq!(canvas.kind(), WorkbenchKind::ElectronicsSimulation);
            });
            study.type_into("export-option-supply".into(), "15");
            study.wait_for_export();
            let files = study.create("arm_electronics").await;
            opens(&CIRCUITS, "ZEE_CIRCUITJS", &files[0], &app).await;
        }

        // Prediction needs a computer, and an integral cannot be a spring.
        let is_offered = |frame: &StudyFrame, id: &str| {
            let mut formats = frame.formats().iter();
            formats.any(|format| format.id == id && format.problem.is_none())
        };
        study.set(1, "Controller", "1");
        study.wait_until("only software is offered", |frame| {
            is_offered(frame, "c")
                && !is_offered(frame, "circuit")
                && !is_offered(frame, "mechanism")
        });
        study.act(Undo);
        study.wait_until("it is a PID again", |frame| is_offered(frame, "circuit"));
        study.set(1, "Integral", "0");
        study.wait_until("a spring can do it", |frame| is_offered(frame, "mechanism"));
        if has("ZEE_MECHANISM") {
            study.act(Export);
            study.wait_for_export();
            study.canvas.update(study.cx, |canvas, cx| {
                canvas.choose_format("mechanism".into(), cx);
            });
            study.wait_for_export();
            let files = study.create("arm_springs").await;
            opens(&MECHANISMS, "ZEE_MECHANISM", &files[0], &app).await;
        }
        study.save().await;
    }

    #[gpui::test]
    async fn test_designs_a_controller_from_poles_and_zeros(cx: &mut TestAppContext) {
        let Some(mut study) = open_study::<Control>(&CONTROLLERS, "arm.control", cx).await else {
            return;
        };
        let shown = |frame: &StudyFrame| {
            let ids = frame.charts.iter().map(|chart| chart.id.to_string());
            ids.collect::<Vec<_>>()
        };
        study.set(0, "Plant", "5");
        study.wait_until("the plant is a formula", |frame| {
            has_text(frame, 0, "Formula", "10/(s*(s+2))")
        });
        study.set(0, "Formula", "8/(s*(s+3))");
        study.wait_until("the formula is typed", |frame| {
            has_text(frame, 0, "Formula", "8/(s*(s+3))")
        });
        study.change("show_layout", json!({ "index": 2 }));
        study.wait_until("the root locus is shown", |frame| {
            shown(frame).contains(&"locus".to_owned())
        });
        study.change("show_plot", json!({ "id": "nyquist", "is_on": true }));
        study.wait_until("the Nyquist plot is shown", |frame| {
            let plots = &mut frame.plots.iter();
            plots.any(|plot| plot.id == "nyquist" && plot.is_shown)
                && shown(frame).contains(&"nyquist".to_owned())
        });

        study.set(1, "Controller", "2");
        study.wait_until("it is made of poles and zeros", |frame| {
            !frame.blocks().is_empty()
        });
        study.change("add_block", json!({ "id": "lead" }));
        let handles = |frame: &StudyFrame| {
            let mut charts = frame.charts.iter();
            let locus = charts.find(|chart| chart.id == "locus");
            locus.map_or(Vec::new(), |chart| chart.handles.clone())
        };
        study.wait_until("the lead is there", |frame| {
            let handles = handles(frame);
            handles
                .iter()
                .filter(|it| it.id.starts_with("pole"))
                .count()
                > 1
        });

        // A drag with the mouse is one step to undo.
        study.cx.run_until_parked();
        let before = study.canvas.read_with(study.cx, |canvas, _| {
            handles(canvas.live.frame.as_ref().unwrap())
        });
        let held = before.iter().find(|it| it.id.starts_with("zero")).unwrap();
        let bounds = study.cx.debug_bounds("chart-locus").unwrap();
        let start = study.canvas.read_with(study.cx, |canvas, _| {
            let mut charts = canvas.charts.1.iter();
            let chart = charts.find(|chart| chart.id == "locus").unwrap();
            chart.place(bounds, held.at)
        });
        study
            .cx
            .simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        for step in 1..=4 {
            let to = start + gpui::point(px(-8. * step as f32), px(0.));
            study
                .cx
                .simulate_mouse_move(to, MouseButton::Left, Modifiers::default());
        }
        let end = start + gpui::point(px(-32.), px(0.));
        study
            .cx
            .simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        study.wait_for("the zero moved to the left", |canvas| {
            let frame = canvas.live.frame.as_ref().unwrap();
            let after = handles(frame);
            let after = after.iter().find(|it| it.id == held.id);
            let is_sent = !canvas.is_dragging && canvas.next_drag.is_none();
            canvas.hold.is_none() && is_sent && after.is_some_and(|it| it.at[0] < held.at[0] - 0.01)
        });
        study.cx.run_until_parked();
        study.act(Undo);
        study.wait_until("the zero is back", |frame| {
            let after = handles(frame);
            let after = after.iter().find(|it| it.id == held.id);
            after.is_some_and(|it| it.at == held.at)
        });

        study.act(OptimiseController);
        study.wait_for("a better controller is found", |canvas| {
            let search = canvas.search.as_ref();
            search.is_some_and(|search| matches!(search.found, Some(Ok(_))))
        });
        study.cx.run_until_parked();
        assert!(study.cx.debug_bounds("optimise-card").is_some());
        let zeros = |frame: &StudyFrame| {
            let handles = handles(frame).into_iter();
            handles.map(|handle| handle.at).collect::<Vec<_>>()
        };
        study
            .canvas
            .update(study.cx, |canvas, cx| canvas.use_found(cx));
        let last: Vec<_> = before.iter().map(|handle| handle.at).collect();
        study.wait_until("it is used", |frame| zeros(frame) != last);
        study.save().await;
        let text = std::fs::read_to_string(&study.file).unwrap();
        assert!(
            text.contains("nyquist") && text.contains("8/(s*(s+3))"),
            "{text}"
        );
    }

    async fn is_one_solid(file: &Path, cx: &TestAppContext) {
        let engine = SolidCraft::locate(file.to_path_buf());
        let connection = engine.connect(&cx.executor()).unwrap();
        engine.open(&connection, file).await.unwrap();
        let reply = engine.run_raw(&connection, "component.properties", json!({}));
        let parts: Value = serde_json::from_str(&reply.await.unwrap()).unwrap();
        let bodies = parts["bodies"].as_array().unwrap();
        assert_eq!(bodies.len(), 1, "{parts}");
        assert_eq!(bodies[0]["closed"], true, "{parts}");
    }

    #[gpui::test]
    async fn test_a_wing_flies_and_becomes_a_part(cx: &mut TestAppContext) {
        let app = cx.clone();
        let Some(mut study) = open_study::<Wing>(&WINGS, "glider.wing", cx).await else {
            return;
        };
        study.wait_until("the fluid flows", |frame| {
            frame.can_run && engineering_workbench::LiveFrame::is_running(frame)
        });
        study.cx.run_until_parked();
        assert!(study.cx.debug_bounds("wind-tunnel").is_some());
        study.act(ToggleRunning);
        study.wait_until("it stands still", |frame| {
            !engineering_workbench::LiveFrame::is_running(frame)
        });
        study.type_into("part-3-value-1".into(), "9");
        study.wait_until("the angle is typed", |frame| {
            has_text(frame, 3, "Angle", "9°")
        });
        study.change("add_slider", json!({ "part": 3, "row": 1 }));
        study.wait_until("there is a slider", |frame| {
            engineering_workbench::LiveFrame::sliders(frame).len() == 1
        });
        study.set(0, "Fluid", "1");
        study.wait_until("it is in water", |frame| {
            has_text(frame, 0, "Depth", "1 m") && !frame.warnings.is_empty()
        });
        study.act(Undo);

        // A thin plate with a round nose, once around from its end.
        let sides = [1., -1.].map(|side: f64| {
            let points = (0..=12).map(move |index| {
                let x = 1. - f64::from(index) / 12.;
                (x, side * 0.1 * (x.sqrt() - x))
            });
            points.collect::<Vec<_>>()
        });
        let [upper, lower] = sides;
        let around = upper.into_iter().chain(lower.into_iter().rev().skip(1));
        let lines = around.map(|(x, y)| format!("{x:.5} {y:.5}\n"));
        let aerofoil = study.root().join("plate.dat");
        std::fs::write(&aerofoil, lines.collect::<String>()).unwrap();
        let sent = study.canvas.update(study.cx, |canvas, cx| {
            canvas.send_file("import_aerofoil", aerofoil, cx)
        });
        sent.await.unwrap();
        study.wait_until("the aerofoil is imported", |frame| {
            frame.sections[1].readings[0] == "plate"
        });
        study.act(Undo);
        let other = study.file.clone();
        let sent = study.canvas.update(study.cx, |canvas, cx| {
            canvas.send_file("compare", other, cx)
        });
        sent.await.unwrap();
        study.wait_until("it is compared with its file", |frame| {
            frame.charts[0]
                .lines
                .iter()
                .any(|line| line.name == "glider")
                && frame.sections.len() == 5
        });
        let table = study.root().join("lift.csv");
        let written = study.canvas.update(study.cx, |canvas, cx| {
            canvas.write_table("lift".into(), table.clone(), cx)
        });
        written.await.unwrap();
        let text = std::fs::read_to_string(table).unwrap();
        assert!(text.contains("glider: Lift Coefficient"), "{text}");
        study.change("stop_comparing", json!({}));
        study.change("show_layout", json!({ "index": 3 }));
        study.wait_until("the sweep is shown", |frame| {
            frame.charts.iter().any(|chart| chart.id == "sweep") && has_text(frame, 4, "To", "12°")
        });

        study.save().await;
        let text = std::fs::read_to_string(&study.file).unwrap();
        assert!(text.contains("\"angle\": 9.0"), "{text}");

        study.act(TransferDesign);
        study.wait_for_export();
        study.canvas.read_with(study.cx, |canvas, _| {
            assert_eq!(canvas.kind(), WorkbenchKind::PropellerDesign);
        });
        study.type_into("export-option-blades".into(), "3");
        study.wait_for_export();
        let files = study.create("glider_blades").await;
        assert_eq!(files, [study.root().join("glider_blades.propeller")]);
        opens(&PROPELLERS, "ZEE_STUDIES", &files[0], &app).await;
        let text = std::fs::read_to_string(&files[0]).unwrap();
        assert!(text.contains("\"blades\": 3"), "{text}");

        if has("ZEE_SOLIDCRAFT") {
            study.act(Export);
            study.wait_for_export();
            study.type_into("export-option-edge".into(), "0.8");
            study.wait_for_export();
            let files = study.create("glider_part").await;
            is_one_solid(&files[0], &app).await;
        }
    }

    #[gpui::test]
    async fn test_moves_the_layer_of_the_3d_tunnel(cx: &mut TestAppContext) {
        let Some(mut study) = open_study::<Wing>(&WINGS, "glider.wing", cx).await else {
            return;
        };
        study.cx.run_until_parked();
        let switch = study.cx.debug_bounds("tunnel-switch").unwrap();
        let end = switch.right_center() - gpui::point(px(12.), px(0.));
        study.cx.simulate_click(end, Modifiers::default());
        study.wait_until("the tunnel is there", |frame| {
            frame.space().is_some_and(|space| space.state.is_none())
        });
        study.cx.run_until_parked();
        study.wait_until("the shape came once", |frame| {
            frame.space().is_some_and(|space| space.shape.is_none())
        });
        let layer = |frame: &StudyFrame| frame.space().and_then(|space| space.layer_share(0));
        let before = study.canvas.read_with(study.cx, |canvas, _| {
            assert!(canvas.space.known_shape().is_some());
            layer(canvas.live.frame.as_ref().unwrap()).unwrap()
        });

        // A person takes the first layer near its upper corner, beside the second.
        let on_screen = |study: &mut TestStudy<Wing>, shares: [f32; 3]| {
            study.canvas.read_with(study.cx, |canvas, _| {
                let view = &canvas.space;
                let space = canvas.live.frame.as_ref().unwrap().space().unwrap();
                let camera = view.camera.unwrap();
                let place = std::array::from_fn(|side| shares[side] * (space.size[side] - 1.));
                let offset = engineering_workbench::camera::subtract(place, camera.target);
                let across = engineering_workbench::camera::dot(offset, camera.right);
                let up = engineering_workbench::camera::dot(offset, camera.up);
                let middle = view.bounds.center();
                middle + gpui::point(px(across * camera.scale), px(-up * camera.scale))
            })
        };
        let start = on_screen(&mut study, [before, 0.9, 0.8]);
        let none = Modifiers::default();
        study.cx.simulate_mouse_down(start, MouseButton::Left, none);
        for step in 1..=4 {
            let to = start + gpui::point(px(10. * step as f32), px(0.));
            study.cx.simulate_mouse_move(to, MouseButton::Left, none);
        }
        let end = start + gpui::point(px(40.), px(0.));
        study.cx.simulate_mouse_up(end, MouseButton::Left, none);
        study.wait_for("the layer moved with the flow", |canvas| {
            let share = canvas.live.frame.as_deref().and_then(layer);
            let is_sent = !canvas.is_dragging && canvas.next_drag.is_none();
            is_sent && share.is_some_and(|share| share > before + 0.02)
        });
        study.act(Undo);
        study.wait_until("the layer is back", |frame| {
            layer(frame).is_some_and(|share| (share - before).abs() < 1e-3)
        });

        let probe = |frame: &StudyFrame| frame.space().map(|space| space.probe);
        let last = study.canvas.read_with(study.cx, |canvas, _| {
            probe(canvas.live.frame.as_ref().unwrap())
        });
        let start = start + gpui::point(px(6.), px(-12.));
        study.cx.simulate_click(start, none);
        study.wait_until("the probe is on the layer", |frame| {
            probe(frame) != last
                && frame.space().is_some_and(|space| {
                    (space.probe[0] / (space.size[0] - 1.) - before).abs() < 0.01
                })
        });
        // The menu of the second layer puts it where the wing is, and beside it.
        let second = |frame: &StudyFrame| frame.space().and_then(|space| space.layer_share(1));
        let [centre, half] = study.canvas.read_with(study.cx, |canvas, _| {
            let space = canvas.live.frame.as_ref().unwrap().space().unwrap();
            assert_eq!(space.layers[1].axis, 1, "it shows a section of the wing");
            [0., space.offsets[1].1].map(|far| space.share_from_centre(1, far).unwrap())
        });
        let was = study.canvas.read_with(study.cx, |canvas, _| {
            second(canvas.live.frame.as_ref().unwrap()).unwrap()
        });
        let place = on_screen(&mut study, [0.2, was, 0.8]);
        let open = |study: &mut TestStudy<Wing>, place| {
            study
                .cx
                .simulate_mouse_down(place, MouseButton::Right, none);
            study.cx.simulate_mouse_up(place, MouseButton::Right, none);
            study.cx.run_until_parked();
            study
                .canvas
                .read_with(study.cx, |canvas, _| assert!(canvas.has_layer_menu()));
        };
        open(&mut study, place);
        study.cx.dispatch_action(menu::SelectFirst);
        study.cx.dispatch_action(menu::Confirm);
        study.wait_until("the second layer is on the wing", |frame| {
            second(frame).is_some_and(|share| (share - centre).abs() < 2e-3)
        });
        study.cx.run_until_parked();
        study
            .canvas
            .read_with(study.cx, |canvas, _| assert!(!canvas.has_layer_menu()));
        study.canvas.update(study.cx, |canvas, cx| {
            canvas.place_layer(1, half, cx);
        });
        study.wait_until("it is beside its middle", |frame| {
            second(frame).is_some_and(|share| (share - half).abs() < 2e-3)
                && layer(frame).is_some_and(|share| (share - before).abs() < 1e-3)
        });
        study.set(3, "Show", "3");
        study.wait_until("it shows turbulence and what the probe finds", |frame| {
            frame.space().is_some_and(|space| {
                space.view == crate::tunnel::View::Turbulence
                    && space.charts.len() == 2
                    && space.readings.len() > 1
                    && !space.charts[0].lines[0].points.is_empty()
            })
        });
        #[cfg(target_os = "macos")]
        if let Some(file) = std::env::var_os("ZEE_PICTURE") {
            let frame = study
                .canvas
                .update(study.cx, |canvas, cx| canvas.space_frame(cx).unwrap());
            let pixels = engineering_workbench::native_canvas::picture::<
                crate::space_renderer::SpaceRenderer,
            >(&frame, 900, 750);
            std::fs::write(file, pixels.unwrap().concat()).unwrap();
        }
        let start = switch.left_center() + gpui::point(px(12.), px(0.));
        study.cx.simulate_click(start, none);
        study.wait_until("the section is back", |frame| frame.flow().is_some());
        study.save().await;
    }

    #[gpui::test]
    async fn test_a_heat_sink_is_chosen_and_becomes_a_part(cx: &mut TestAppContext) {
        let app = cx.clone();
        let opened = open_study::<Heat>(&HEAT_ESTIMATES, "chip.heat", cx).await;
        let Some(mut study) = opened else {
            return;
        };
        let cooling = |frame: &StudyFrame| {
            let shown = frame.sections.iter().flat_map(|section| &section.values);
            let shown = shown.filter_map(|value| match &value.kind {
                ValueKind::Text { text } => Some(format!("{} {text}", value.name)),
                _ => None,
            });
            shown.collect::<Vec<_>>().join(", ")
        };
        study.set(1, "Heat", "12");
        study.wait_until("the chip gives off 12 W", |frame| {
            has_text(frame, 1, "Heat", "12 W")
        });
        let before = study.canvas.read_with(study.cx, |canvas, _| {
            cooling(canvas.live.frame.as_ref().unwrap())
        });
        study.change("tune", json!({ "style": "sink" }));
        study.wait_until("the heat sink fits the heat", |frame| {
            cooling(frame) != before
        });
        study.save().await;
        if has("ZEE_SOLIDCRAFT") {
            study.act(Export);
            study.wait_for_export();
            let files = study.create("heat_sink").await;
            is_one_solid(&files[0], &app).await;
        }
    }

    #[gpui::test]
    async fn test_a_propeller_becomes_a_part(cx: &mut TestAppContext) {
        let app = cx.clone();
        let opened = open_study::<Propeller>(&PROPELLERS, "drone.propeller", cx).await;
        let Some(mut study) = opened else {
            return;
        };
        study.type_into("part-2-value-2".into(), "3");
        study.wait_until("it has three blades", |frame| {
            has_text(frame, 2, "Blades", "3")
        });
        study.save().await;
        if has("ZEE_SOLIDCRAFT") {
            study.act(Export);
            study.wait_for_export();
            let files = study.create("drone_part").await;
            is_one_solid(&files[0], &app).await;

            // A propeller for a ship, with blades that lean.
            for (name, text) in [
                ("Diameter", "500"),
                ("Pitch", "450"),
                ("Hub Diameter", "100"),
                ("Chord at Hub", "110"),
                ("Chord in Middle", "150"),
                ("Chord at Tip", "80"),
                ("Blades", "4"),
                ("Skew at Tip", "25"),
                ("Rake", "8"),
            ] {
                study.set(2, name, text);
            }
            study.set(0, "Fluid", "2");
            study.change("show_layout", json!({ "index": 1 }));
            study.wait_until("it is compared with the B-series", |frame| {
                let mut charts = frame.charts.iter();
                charts.any(|chart| chart.id == "open_water" && chart.lines.len() == 6)
                    && has_text(frame, 2, "Rake", "8°")
            });
            study.act(Export);
            study.wait_for_export();
            let files = study.create("ship_part").await;
            is_one_solid(&files[0], &app).await;

            // SolidCraft refuses some narrow blades that lean.
            for (name, text) in [
                ("Diameter", "254"),
                ("Pitch", "120"),
                ("Hub Diameter", "20"),
                ("Chord at Hub", "18"),
                ("Chord in Middle", "28"),
                ("Chord at Tip", "10"),
                ("Blades", "2"),
                ("Skew at Tip", "30"),
                ("Rake", "0"),
            ] {
                study.set(2, name, text);
            }
            study.wait_until("the blades are narrow", |frame| {
                has_text(frame, 2, "Skew at Tip", "30°") && has_text(frame, 2, "Rake", "0°")
            });
            study.act(Export);
            study.wait_for_export();
            let path = study.root().join("narrow_part");
            let create = |canvas: &mut StudyCanvas<_>, cx: &mut Context<_>| {
                canvas.create_at(path.clone(), cx)
            };
            match study.canvas.update(study.cx, create).await {
                Ok(files) => is_one_solid(&files[0], &app).await,
                Err(error) => {
                    let message = format!("{error:#}");
                    assert!(message.contains("Blade"), "{message}");
                    assert!(!message.contains(['{', '\n']), "{message}");
                    assert!(!path.with_extension("sc").exists());
                }
            }
        }
    }
}
