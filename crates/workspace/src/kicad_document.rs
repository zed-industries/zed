use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use gpui::{
    BackgroundExecutor, Bounds, ClipboardItem, CursorStyle, DevicePixels, Entity, EventEmitter,
    FocusHandle, Focusable, ImageSource, ListHorizontalSizingBehavior, MouseButton, MouseDownEvent,
    MouseUpEvent, Pixels, Point, RenderImage, ScrollEvent, Size, SvgRenderer, SvgSize, Task,
    actions, canvas, img, size, uniform_list, white,
};
use itertools::Itertools as _;
use language::Capability;
use project::{Project, ProjectPath, trusted_worktrees::TrustedWorktrees};
use settings::Settings as _;
use sha2::{Digest, Sha256};
use theme_settings::ThemeSettings;
use ui::prelude::*;
use util::command::{Command, new_command};
use uuid::Uuid;

use crate::{
    Item, ItemNavHistory,
    item::{ItemBufferKind, ItemEvent, SaveOptions},
};

mod editing;
mod persistence;

actions!(kicad, [RunErc, RunDrc]);

use editing::Inspector;

const CLI_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_ZOOM: f32 = 4.;

#[derive(Clone, Copy)]
enum DesignKind {
    Schematic,
    Board,
}

impl DesignKind {
    fn cli_group(self) -> &'static str {
        match self {
            Self::Schematic => "sch",
            Self::Board => "pcb",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Schematic => "KiCad Schematic",
            Self::Board => "KiCad PCB",
        }
    }

    fn check(self) -> &'static str {
        match self {
            Self::Schematic => "erc",
            Self::Board => "drc",
        }
    }

    fn check_label(self) -> &'static str {
        match self {
            Self::Schematic => "Run ERC",
            Self::Board => "Run DRC",
        }
    }

    fn report_label(self) -> &'static str {
        match self {
            Self::Schematic => "ERC Report",
            Self::Board => "DRC Report",
        }
    }
}

struct ScratchDirectory(PathBuf);

impl ScratchDirectory {
    fn new() -> Result<Self> {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        let path = std::env::temp_dir().join(format!("iee-kicad-{}", Uuid::new_v4()));
        builder
            .create(&path)
            .context("Could not create KiCad scratch directory")?;
        Ok(Self(path))
    }
}

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            log::warn!("Could not remove KiCad scratch directory: {error}");
        }
    }
}

struct PreviewPage {
    label: SharedString,
    file: PathBuf,
}

struct Preview {
    directory: Arc<ScratchDirectory>,
    pages: Vec<PreviewPage>,
}

struct CheckReport {
    lines: Vec<SharedString>,
    width_measure_ix: usize,
}

pub(crate) struct KiCadDocument {
    project: Entity<Project>,
    dirty: bool,
    abs_path: Arc<Path>,
    project_path: ProjectPath,
    filename: SharedString,
    kind: DesignKind,
    focus_handle: FocusHandle,
    nav_history: Option<ItemNavHistory>,
    preview: Option<Preview>,
    preview_error: Option<SharedString>,
    preview_job: Option<Task<()>>,
    page_ix: usize,
    image: Option<Result<Arc<RenderImage>, SharedString>>,
    image_job: Option<Task<()>>,
    zoom: f32,
    pan: Point<Pixels>,
    drag_position: Option<Point<Pixels>>,
    viewport: Option<Bounds<Pixels>>,
    showing_report: bool,
    report: Option<Result<Arc<CheckReport>, SharedString>>,
    check_job: Option<Task<()>>,
    inspector: Option<Inspector>,
}

impl KiCadDocument {
    pub(crate) fn new(
        project: Entity<Project>,
        abs_path: PathBuf,
        project_path: ProjectPath,
        cx: &mut Context<Self>,
    ) -> Self {
        let kind = if abs_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("kicad_pcb"))
        {
            DesignKind::Board
        } else {
            DesignKind::Schematic
        };
        let filename = SharedString::new(
            abs_path
                .file_name()
                .unwrap_or(abs_path.as_os_str())
                .to_string_lossy(),
        );
        cx.subscribe(&project, |this, _, event, cx| {
            if let project::Event::WorktreeUpdatedEntries(id, entries) = event
                && *id == this.project_path.worktree_id
                && entries.iter().any(|(path, _, change)| {
                    !matches!(change, project::PathChange::Loaded)
                        && !path
                            .components()
                            .any(|part| part.starts_with(".iee-kicad-"))
                        && (path == &this.project_path.path
                            || matches!(
                                path.extension(),
                                Some(
                                    "kicad_pro"
                                        | "kicad_dru"
                                        | "kicad_sym"
                                        | "kicad_mod"
                                        | "kicad_sch"
                                )
                            )
                            || matches!(path.file_name(), Some("sym-lib-table" | "fp-lib-table")))
                })
            {
                this.invalidate_outputs(cx);
            }
        })
        .detach();
        let mut this = Self {
            project,
            dirty: false,
            abs_path: abs_path.into(),
            project_path,
            filename,
            kind,
            focus_handle: cx.focus_handle(),
            nav_history: None,
            preview: None,
            preview_error: None,
            preview_job: None,
            page_ix: 0,
            image: None,
            image_job: None,
            zoom: 1.,
            pan: Point::default(),
            drag_position: None,
            viewport: None,
            showing_report: false,
            report: None,
            check_job: None,
            inspector: None,
        };
        cx.on_release(|this, cx| {
            this.release_image(cx);
            if let Some(preview) = this.preview.take() {
                cx.background_spawn(async move { drop(preview) }).detach();
            }
        })
        .detach();
        this.refresh_preview(cx);
        this
    }

    fn invalidate_outputs(&mut self, cx: &mut Context<Self>) {
        self.check_job = None;
        self.report = None;
        self.showing_report = false;
        self.preview_job = None;
        self.image_job = None;
        self.release_image(cx);
        if let Some(preview) = self.preview.take() {
            cx.background_spawn(async move { drop(preview) }).detach();
        }
        self.preview_error = Some("Saved inputs changed. Refresh Preview and rerun checks.".into());
        cx.notify();
    }

    fn trusted_root(&self, editing: bool, cx: &mut App) -> Result<Arc<Path>> {
        let project = self.project.read(cx);
        ensure!(project.is_local(), "KiCad requires a local project.");
        ensure!(
            !editing || !project.is_read_only(cx),
            "This project is read-only."
        );
        let id = self.project_path.worktree_id;
        let root = project
            .worktree_for_id(id, cx)
            .context("Worktree is unavailable.")?
            .read(cx)
            .abs_path();
        ensure!(
            project.absolute_path(&self.project_path, cx).as_deref()
                == Some(self.abs_path.as_ref()),
            "The project path changed. Reopen this design."
        );
        let store = project.worktree_store();
        let trust =
            TrustedWorktrees::try_get_global(cx).context("Worktree trust is unavailable.")?;
        ensure!(
            trust.update(cx, |trust, cx| trust.require_trust(&store, id, cx)),
            "KiCad is disabled in restricted worktrees. Trust the project before retrying."
        );
        Ok(root)
    }

    fn refresh_preview(&mut self, cx: &mut Context<Self>) {
        self.showing_report = false;
        self.preview_error = None;
        let root = self.trusted_root(false, cx);
        let path = self.abs_path.clone();
        let kind = self.kind;
        let executor = cx.background_executor().clone();
        let task = cx.background_spawn(async move {
            let path = checked_path(&path, &root?)?;
            export_preview(&path, kind, &executor).await
        });
        self.preview_job = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.preview_job = None;
                match result {
                    Ok(preview) => {
                        let selected = this.preview.as_ref().and_then(|previous| {
                            let file = &previous.pages[this.page_ix].file;
                            preview.pages.iter().position(|page| &page.file == file)
                        });
                        if let Some(previous) = this.preview.replace(preview) {
                            cx.background_spawn(async move { drop(previous) }).detach();
                        }
                        this.select_page(selected.unwrap_or(0), cx);
                    }
                    Err(error) => {
                        this.preview_error = Some(display_error(error));
                        cx.notify();
                    }
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn select_page(&mut self, page_ix: usize, cx: &mut Context<Self>) {
        let Some(preview) = &self.preview else {
            return;
        };
        let Some(page) = preview.pages.get(page_ix) else {
            return;
        };
        let file = page.file.clone();
        let directory = preview.directory.clone();
        let renderer = cx.svg_renderer();
        self.release_image(cx);
        self.page_ix = page_ix;
        self.reset_preview();
        self.viewport = None;
        let task =
            cx.background_spawn(async move { rasterize_page(&renderer, &directory.0.join(file)) });
        self.image_job = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.image = Some(result.map_err(display_error));
                this.image_job = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn release_image(&mut self, cx: &mut App) {
        if let Some(Ok(image)) = self.image.take() {
            cx.drop_image(image, None);
        }
    }

    fn run_check(&mut self, cx: &mut Context<Self>) {
        if self.kicad_busy() || self.dirty {
            return;
        }
        self.showing_report = true;
        self.report = None;
        let root = self.trusted_root(false, cx);
        let path = self.abs_path.clone();
        let kind = self.kind;
        let executor = cx.background_executor().clone();
        let task = cx.background_spawn(async move {
            let path = checked_path(&path, &root?)?;
            check_design(&path, kind, &executor).await
        });
        self.check_job = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.report = Some(result.map(Arc::new).map_err(display_error));
                this.check_job = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn kicad_busy(&self) -> bool {
        self.preview_job.is_some()
            || self.check_job.is_some()
            || self.inspector.as_ref().is_some_and(Inspector::is_busy)
    }

    fn render_toolbar(&self, cx: &Context<Self>) -> impl IntoElement {
        let kicad_busy = self.kicad_busy();
        v_flex()
            .flex_none()
            .gap_1()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                Label::new(self.kind.title())
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .child(
                        toolbar_button("preview", "Preview")
                            .disabled(!self.showing_report)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.showing_report = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        toolbar_button("refresh-preview", "Refresh Preview")
                            .disabled(kicad_busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.showing_report = false;
                                this.refresh_preview(cx);
                            })),
                    )
                    .child(
                        toolbar_button("edit-components", "Edit Components")
                            .disabled(kicad_busy)
                            .on_click(cx.listener(|this, _, _, cx| this.show_inspector(cx))),
                    )
                    .child(
                        toolbar_button("run-check", self.kind.check_label())
                            .disabled(kicad_busy || self.dirty)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.focus_handle.focus(window, cx);
                                this.run_check(cx);
                            })),
                    )
                    .when(self.report.is_some() || self.check_job.is_some(), |bar| {
                        bar.child(
                            toolbar_button("show-report", self.kind.report_label())
                                .disabled(self.showing_report)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.showing_report = true;
                                    cx.notify();
                                })),
                        )
                    }),
            )
    }

    fn reset_preview(&mut self) {
        self.zoom = 1.;
        self.pan = Point::default();
        self.drag_position = None;
    }

    fn plot_size(&self) -> Option<Size<Pixels>> {
        let view = self.viewport?.size;
        let image = self
            .image
            .as_ref()?
            .as_ref()
            .ok()?
            .size(0)
            .map(|v| px(v.0 as f32));
        if view.width <= px(0.)
            || view.height <= px(0.)
            || image.width <= px(0.)
            || image.height <= px(0.)
        {
            return None;
        }
        let fit = (view.width / image.width).min(view.height / image.height);
        let scale = fit * self.zoom;
        Some(image.map(|v| v * scale))
    }

    fn clamp_pan(&mut self) {
        if let Some((bounds, plot)) = self.viewport.zip(self.plot_size()) {
            let limit = (plot - bounds.size).map(|v| v.max(px(0.)) / 2.);
            self.pan.x = self.pan.x.clamp(-limit.width, limit.width);
            self.pan.y = self.pan.y.clamp(-limit.height, limit.height);
        }
    }

    fn pan_preview(&mut self, delta: Point<Pixels>, cx: &mut Context<Self>) {
        let old = self.pan;
        self.pan += delta;
        self.clamp_pan();
        if self.pan != old {
            cx.notify();
        }
    }

    fn set_preview_zoom(
        &mut self,
        zoom: f32,
        anchor: Option<Point<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.viewport else { return };
        let zoom = zoom.clamp(1., MAX_ZOOM);
        if zoom == self.zoom {
            return;
        }
        if zoom == 1. {
            self.reset_preview();
        } else {
            let center = view.center();
            self.pan += (anchor.unwrap_or(center) - center - self.pan) * (1. - zoom / self.zoom);
            self.zoom = zoom;
            self.clamp_pan();
        }
        cx.notify();
    }

    fn scroll_preview(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(px(20.));
        if event.delta.precise() && !event.modifiers.control && !event.modifiers.platform {
            self.pan_preview(delta, cx);
        } else {
            let step = f32::from(delta.y) * 0.01;
            let factor = if step > 0. {
                1. + step
            } else {
                1. / (1. - step)
            };
            self.set_preview_zoom(self.zoom * factor, Some(event.position), cx);
        }
        cx.stop_propagation();
    }

    fn start_pan(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.drag_position = Some(event.position);
        cx.stop_propagation();
        cx.notify();
    }

    fn end_pan(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.drag_position.take().is_some() {
            cx.notify();
        }
    }

    fn render_plot(&self, image: &Arc<RenderImage>, cx: &Context<Self>) -> impl IntoElement {
        let document = cx.weak_entity();
        let viewport = self.viewport;
        div()
            .id("kicad-plot")
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            // KiCad's plot colors and white drill holes are intended for a white page.
            .bg(white())
            .child(
                canvas(
                    move |bounds, _, cx| {
                        if viewport != Some(bounds) {
                            // The first prepaint precedes window registration for this view.
                            cx.defer(move |cx| {
                                document
                                    .update(cx, |this, cx| {
                                        this.viewport = Some(bounds);
                                        this.clamp_pan();
                                        cx.notify();
                                    })
                                    .ok();
                            });
                        }
                    },
                    |_, _, _, _| {},
                )
                .size_full(),
            )
            .when_some(viewport.zip(self.plot_size()), |plot, (bounds, scaled)| {
                let origin = bounds.size.center() + self.pan - scaled.center();
                plot.cursor(if self.drag_position.is_some() {
                    CursorStyle::ClosedHand
                } else {
                    CursorStyle::OpenHand
                })
                .on_scroll(cx.listener(Self::scroll_preview))
                .on_pinch(cx.listener(|this, event: &gpui::PinchEvent, _, cx| {
                    this.set_preview_zoom(this.zoom * (1. + event.delta), Some(event.position), cx);
                    cx.stop_propagation();
                }))
                .on_mouse_down(MouseButton::Left, cx.listener(Self::start_pan))
                .on_mouse_down(MouseButton::Middle, cx.listener(Self::start_pan))
                .on_mouse_up(MouseButton::Left, cx.listener(Self::end_pan))
                .on_mouse_up(MouseButton::Middle, cx.listener(Self::end_pan))
                .on_mouse_up_out(MouseButton::Left, cx.listener(Self::end_pan))
                .on_mouse_up_out(MouseButton::Middle, cx.listener(Self::end_pan))
                .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                    if let Some(last) = this.drag_position {
                        if matches!(
                            event.pressed_button,
                            Some(MouseButton::Left | MouseButton::Middle)
                        ) {
                            this.drag_position = Some(event.position);
                            this.pan_preview(event.position - last, cx);
                            cx.stop_propagation();
                        } else {
                            this.drag_position = None;
                            cx.notify();
                        }
                    }
                }))
                .child(
                    img(ImageSource::Render(image.clone()))
                        .debug_selector(|| "kicad-plot-image".into())
                        .absolute()
                        .left(origin.x)
                        .top(origin.y)
                        .w(scaled.width)
                        .h(scaled.height),
                )
            })
    }

    fn render_preview(&self, cx: &Context<Self>) -> AnyElement {
        let mut body = v_flex().flex_1().min_h_0().min_w_0().overflow_hidden();
        if let Some(error) = &self.preview_error {
            body = body.child(status(error.clone(), Color::Error));
        } else if self.preview_job.is_some() {
            body = body.child(status(
                "Generating preview from the saved design…",
                Color::Muted,
            ));
        }
        let Some(preview) = &self.preview else {
            return body.into_any_element();
        };

        body.child(self.render_preview_controls(preview, cx))
            .child(match &self.image {
                Some(Ok(image)) => self.render_plot(image, cx).into_any_element(),
                Some(Err(error)) => status(error.clone(), Color::Error).into_any_element(),
                None => status("Rendering preview…", Color::Muted).into_any_element(),
            })
            .into_any_element()
    }

    fn render_preview_controls(&self, preview: &Preview, cx: &Context<Self>) -> impl IntoElement {
        let page_count = preview.pages.len();
        let image_ready = self.plot_size().is_some();

        h_flex()
            .gap_1()
            .px_3()
            .py_2()
            .flex_none()
            .flex_wrap()
            .when(page_count > 1, |bar| {
                bar.child(
                    toolbar_button("previous-page", "Previous")
                        .disabled(self.page_ix == 0)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.select_page(this.page_ix.saturating_sub(1), cx);
                        })),
                )
                .child(
                    toolbar_button("next-page", "Next")
                        .disabled(self.page_ix + 1 >= page_count)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.select_page(this.page_ix + 1, cx);
                        })),
                )
            })
            .child(
                toolbar_button("zoom-out", "Zoom Out")
                    .disabled(!image_ready || self.zoom == 1.)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_preview_zoom(this.zoom / 2., None, cx);
                    })),
            )
            .child(
                toolbar_button("zoom-in", "Zoom In")
                    .disabled(!image_ready || self.zoom == MAX_ZOOM)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_preview_zoom(this.zoom * 2., None, cx);
                    })),
            )
            .child(
                toolbar_button("fit-plot", "Fit")
                    .disabled(!image_ready)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.reset_preview();
                        cx.notify();
                    })),
            )
            .when(image_ready, |bar| {
                bar.child(Label::new(format!("{:.0}%", self.zoom * 100.)).size(LabelSize::Small))
            })
            .child(
                Label::new(format!(
                    "{} of {} · {}",
                    self.page_ix + 1,
                    page_count,
                    preview.pages[self.page_ix].label
                ))
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
    }

    fn render_report(&self, cx: &Context<Self>) -> AnyElement {
        let mut panel = v_flex().flex_1().min_h_0().min_w_0().overflow_hidden();
        if self.check_job.is_some() {
            panel = panel.child(
                h_flex()
                    .gap_2()
                    .p_3()
                    .flex_wrap()
                    .child(Label::new("Checking the saved design with KiCad…").color(Color::Muted))
                    .child(
                        toolbar_button("cancel-check", "Cancel").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.check_job = None;
                                if this.report.is_none() {
                                    this.showing_report = false;
                                }
                                cx.notify();
                            },
                        )),
                    ),
            );
        }
        match &self.report {
            Some(Ok(report)) => {
                let report = report.clone();
                let font_family = ThemeSettings::get_global(cx).buffer_font.family.clone();
                let width_measure_ix = report.width_measure_ix;
                panel
                    .child(
                        h_flex()
                            .p_3()
                            .gap_2()
                            .child(Label::new(self.kind.report_label()))
                            .child(toolbar_button("copy-report", "Copy Report").on_click(
                                cx.listener(|this, _, _, cx| {
                                    if let Some(Ok(report)) = &this.report {
                                        let text = report
                                            .lines
                                            .iter()
                                            .map(|line| line.as_ref())
                                            .join("\n");
                                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                                    }
                                }),
                            )),
                    )
                    .child(
                        uniform_list(
                            "kicad-report-lines",
                            report.lines.len(),
                            move |range, _, _| {
                                report.lines[range]
                                    .iter()
                                    .map(|line| {
                                        div()
                                            .px_3()
                                            .h_5()
                                            .line_height(rems(1.25))
                                            .text_sm()
                                            .font_family(font_family.clone())
                                            .whitespace_nowrap()
                                            .child(line.clone())
                                    })
                                    .collect::<Vec<_>>()
                            },
                        )
                        .with_width_from_item(Some(width_measure_ix))
                        .with_horizontal_sizing_behavior(
                            ListHorizontalSizingBehavior::Unconstrained,
                        )
                        .flex_1()
                        .min_h_0()
                        .min_w_0(),
                    )
            }
            Some(Err(error)) => panel.child(status(error.clone(), Color::Error)),
            None => panel,
        }
        .into_any_element()
    }
}

impl Focusable for KiCadDocument {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<()> for KiCadDocument {}

impl Item for KiCadDocument {
    type Event = ();

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.filename.clone()
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(SharedString::new(self.abs_path.to_string_lossy()))
    }

    fn active_project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }

    fn capability(&self, _: &App) -> Capability {
        if self.dirty {
            Capability::ReadWrite
        } else {
            Capability::ReadOnly
        }
    }

    fn is_dirty(&self, _: &App) -> bool {
        self.dirty
    }

    fn can_save(&self, _: &App) -> bool {
        self.dirty
    }

    fn to_item_events(_: &(), emit: &mut dyn FnMut(ItemEvent)) {
        emit(ItemEvent::UpdateTab);
        emit(ItemEvent::Edit);
    }

    fn save(
        &mut self,
        options: SaveOptions,
        _: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if options.autosave {
            return Task::ready(Err(anyhow!("KiCad edits require explicit confirmation.")));
        }
        self.save_component(window, cx)
    }

    fn reload(
        &mut self,
        _: Entity<Project>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if self.saving() {
            return Task::ready(Err(anyhow!("Wait for the KiCad save to finish.")));
        }
        self.inspector = None;
        self.dirty = false;
        cx.emit(());
        self.refresh_preview(cx);
        Task::ready(Ok(()))
    }

    fn set_nav_history(&mut self, history: ItemNavHistory, _: &mut Window, _: &mut Context<Self>) {
        self.nav_history = Some(history);
    }

    fn deactivated(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(history) = &mut self.nav_history {
            history.push_path(self.project_path.clone(), self.abs_path.to_path_buf(), cx);
        }
    }
}

impl Render for KiCadDocument {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .key_context("KiCadDocument")
            .when(!self.dirty && !self.kicad_busy(), |view| match self.kind {
                DesignKind::Schematic => {
                    view.on_action(cx.listener(|this, _: &RunErc, _, cx| this.run_check(cx)))
                }
                DesignKind::Board => {
                    view.on_action(cx.listener(|this, _: &RunDrc, _, cx| this.run_check(cx)))
                }
            })
            .bg(cx.theme().colors().editor_background)
            .child(self.render_toolbar(cx))
            .child(
                h_flex()
                    .items_stretch()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_hidden()
                    .child(if self.showing_report {
                        self.render_report(cx)
                    } else {
                        self.render_preview(cx)
                    })
                    .when_some(self.render_inspector(cx), |body, inspector| {
                        body.child(inspector)
                    }),
            )
    }
}

fn toolbar_button(id: &'static str, label: &'static str) -> Button {
    Button::new(id, label).style(ButtonStyle::Outlined)
}

fn status(text: impl Into<SharedString>, color: Color) -> impl IntoElement {
    div().flex_none().p_3().child(Label::new(text).color(color))
}

fn checked_path(path: &Path, root: &Path) -> Result<PathBuf> {
    let resolved = path
        .canonicalize()
        .with_context(|| format!("Cannot open {}", path.display()))?;
    let resolved_root = root.canonicalize()?;
    ensure!(
        resolved.starts_with(&resolved_root) && resolved.is_file(),
        "Design is outside the trusted worktree or not a regular file."
    );
    ensure!(
        resolved == resolved_root.join(path.strip_prefix(root)?),
        "Open the original design instead of a symbolic link."
    );
    Ok(resolved)
}

async fn export_preview(
    path: &Path,
    kind: DesignKind,
    executor: &BackgroundExecutor,
) -> Result<Preview> {
    let directory = ScratchDirectory::new()?;
    let pages = match kind {
        DesignKind::Schematic => {
            // KiCad traverses the hierarchy from the root schematic and emits one SVG per sheet.
            let mut command = cli_command(&directory);
            command
                .args(["sch", "export", "svg", "--no-background-color", "--output"])
                .arg(&directory.0)
                .arg(path);
            run_cli(command, executor).await?;
            let mut files = Vec::new();
            for entry in fs::read_dir(&directory.0)? {
                let file = PathBuf::from(entry?.file_name());
                if file.extension().is_some_and(|extension| extension == "svg") {
                    files.push(file);
                }
            }
            files.sort_unstable_by(|a, b| {
                (a.file_stem() != path.file_stem(), a).cmp(&(b.file_stem() != path.file_stem(), b))
            });
            let root = path.file_stem().and_then(|stem| stem.to_str());
            files
                .into_iter()
                .map(|file| {
                    let stem = file
                        .file_stem()
                        .unwrap_or(file.as_os_str())
                        .to_string_lossy();
                    let label = if file.file_stem() == path.file_stem() {
                        "Root schematic".into()
                    } else {
                        SharedString::new(
                            root.and_then(|root| stem.strip_prefix(root))
                                .and_then(|suffix| suffix.strip_prefix('-'))
                                .unwrap_or(&stem),
                        )
                    };
                    PreviewPage { label, file }
                })
                .collect()
        }
        DesignKind::Board => {
            let mut pages = Vec::with_capacity(2);
            for (file, label, layers, mirror) in [
                (
                    "front.svg",
                    "Front copper, silkscreen and outline",
                    "F.Cu,F.Silkscreen,Edge.Cuts",
                    false,
                ),
                (
                    "back.svg",
                    "Back copper, silkscreen and outline (mirrored)",
                    "B.Cu,B.Silkscreen,Edge.Cuts",
                    true,
                ),
            ] {
                let mut command = cli_command(&directory);
                command.args([
                    "pcb",
                    "export",
                    "svg",
                    "--mode-single",
                    "--fit-page-to-board",
                    "--exclude-drawing-sheet",
                    "--layers",
                    layers,
                ]);
                if mirror {
                    command.arg("--mirror");
                }
                command
                    .arg("--output")
                    .arg(directory.0.join(file))
                    .arg(path);
                run_cli(command, executor).await?;
                pages.push(PreviewPage {
                    label: label.into(),
                    file: file.into(),
                });
            }
            pages
        }
    };
    ensure!(
        !pages.is_empty(),
        "KiCad did not export any schematic sheets"
    );
    Ok(Preview {
        directory: Arc::new(directory),
        pages,
    })
}

fn rasterize_page(renderer: &SvgRenderer, path: &Path) -> Result<Arc<RenderImage>> {
    let bytes = fs::read(path).context("Could not read the SVG generated by KiCad")?;
    let svg = renderer
        .parse_svg(&bytes)
        .map_err(|error| anyhow!("Could not parse KiCad's SVG: {error}"))?;
    renderer
        .render_parsed(
            &svg,
            SvgSize::Size(size(DevicePixels(2048), DevicePixels(0))),
        )
        .map_err(|error| anyhow!("Could not render KiCad's SVG: {error}"))
}

async fn check_design(
    path: &Path,
    kind: DesignKind,
    executor: &BackgroundExecutor,
) -> Result<CheckReport> {
    let directory = ScratchDirectory::new()?;
    let report = directory.0.join("check.rpt");
    let revision = file_revision(path)?;
    let mut version = cli_command(&directory);
    version.arg("version");
    let version = run_cli(version, executor).await?;
    let mut command = cli_command(&directory);
    // Do not use --exit-code-violations or either DRC flag that changes the board.
    command
        .args([
            kind.cli_group(),
            kind.check(),
            "--format",
            "report",
            "--severity-all",
            "--output",
        ])
        .arg(&report)
        .arg(path);
    run_cli(command, executor).await?;
    let report = fs::read_to_string(report)
        .context("Could not read the rule-check report generated by KiCad")?;
    ensure!(
        !report.trim().is_empty(),
        "KiCad generated an empty rule-check report"
    );
    ensure!(
        revision == file_revision(path)?,
        "Design changed while checking. Run the check again."
    );
    let mut lines = vec![
        SharedString::from(format!("{} · KiCad {}", path.display(), version.trim())),
        SharedString::from(format!("Saved design SHA-256: {revision}")),
    ];
    lines.extend(
        report
            .lines()
            .map(|line| SharedString::from(line.to_owned())),
    );
    let width_measure_ix = lines
        .iter()
        .enumerate()
        .max_by_key(|(_, line)| line.len())
        .map_or(0, |(ix, _)| ix);
    Ok(CheckReport {
        lines,
        width_measure_ix,
    })
}

fn cli_command(directory: &ScratchDirectory) -> Command {
    let mut command = new_command(
        std::env::var_os("IEE_KICAD_CLI").unwrap_or_else(|| default_cli().as_os_str().into()),
    );
    command.current_dir(&directory.0).kill_on_drop(true);
    command
}

fn default_cli() -> &'static Path {
    #[cfg(target_os = "macos")]
    let executable = {
        let bundled = Path::new("/Applications/KiCad/KiCad.app/Contents/MacOS/kicad-cli");
        if bundled.is_file() {
            bundled
        } else {
            Path::new("kicad-cli")
        }
    };
    #[cfg(not(target_os = "macos"))]
    let executable = Path::new("kicad-cli");
    executable
}

fn file_revision(path: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

async fn run_cli(mut command: Command, executor: &BackgroundExecutor) -> Result<String> {
    let output = futures_lite::future::race(command.output(), async {
        executor.timer(CLI_TIMEOUT).await;
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "KiCad CLI timed out after two minutes",
        ))
    })
    .await;
    let output = match output {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            bail!(
                "KiCad CLI was not found. Install KiCad 10 and make kicad-cli available on PATH."
            );
        }
        output => output?,
    };
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let details = stderr
            .lines()
            .filter(|line| !line.starts_with("Fontconfig warning:"))
            .chain(stdout.lines())
            .filter(|line| !line.trim().is_empty())
            .take(8)
            .join("\n");
        if details.is_empty() {
            bail!("KiCad CLI failed ({})", output.status);
        }
        bail!("KiCad CLI failed ({}):\n{details}", output.status);
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn display_error(error: anyhow::Error) -> SharedString {
    format!("{error:#}").into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WorkbenchKind, Workspace, register_serializable_item, tests::init_test};
    use ::fs::FakeFs;
    use gpui::TestAppContext;
    use serde_json::json;

    #[gpui::test]
    async fn test_workbench_plot_navigation(cx: &mut TestAppContext) {
        use gpui::{ImageFrame, Modifiers, PinchEvent, ScrollDelta, point};

        fn image(w: u32, h: u32) -> Arc<RenderImage> {
            let pixels = vec![255; (w * h * 4) as usize];
            let frame = ImageFrame::from_bgra(w, h, pixels, Duration::ZERO).unwrap();
            Arc::new(RenderImage::from_frames([frame]))
        }

        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({"one.kicad_sch": ""})).await;
        let project = Project::test(fs, ["/root".as_ref()], cx).await;
        let path = PathBuf::from("/root/one.kicad_sch");
        let project_path = project.read_with(cx, |project, cx| {
            project.project_path_for_absolute_path(&path, cx).unwrap()
        });
        let (document, cx) = cx.add_window_view(|_, cx| {
            let mut doc = KiCadDocument::new(project, path, project_path, cx);
            doc.preview_job = None;
            doc.preview = Some(Preview {
                directory: Arc::new(ScratchDirectory::new().unwrap()),
                pages: vec![PreviewPage {
                    label: "Page 1".into(),
                    file: "page.svg".into(),
                }],
            });
            doc.image = Some(Ok(image(20, 10)));
            doc
        });
        cx.run_until_parked();
        let center = document.read_with(cx, |doc, _| doc.viewport.unwrap().center());
        let plot = cx.debug_bounds("kicad-plot-image").expect("measured plot");
        assert!(plot.contains(&center));
        cx.simulate_mouse_move(center, None, Modifiers::default());
        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Lines(point(0., 1.)),
            ..Default::default()
        });
        document.read_with(cx, |doc, _| assert!(doc.zoom > 1. && doc.zoom < 2.));
        cx.simulate_event(PinchEvent {
            position: center,
            delta: 0.5,
            ..Default::default()
        });
        document.read_with(cx, |doc, _| assert!(doc.zoom > 1.5));
        for modifiers in [
            Modifiers {
                control: true,
                ..Default::default()
            },
            Modifiers {
                platform: true,
                ..Default::default()
            },
        ] {
            let zoom = document.read_with(cx, |doc, _| doc.zoom);
            cx.simulate_event(ScrollEvent {
                position: center,
                delta: ScrollDelta::Pixels(point(px(0.), px(20.))),
                modifiers,
                ..Default::default()
            });
            document.read_with(cx, |doc, _| assert!(doc.zoom > zoom));
        }
        let delta = point(px(10.), px(0.));
        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Pixels(delta),
            ..Default::default()
        });
        document.read_with(cx, |doc, _| assert_eq!(doc.pan, delta));
        for button in [MouseButton::Left, MouseButton::Middle] {
            cx.simulate_mouse_down(center, button, Modifiers::default());
            cx.simulate_mouse_move(center + delta, button, Modifiers::default());
            document.read_with(cx, |doc, _| assert!(doc.pan.x > delta.x));
            cx.simulate_mouse_up(point(px(1.), px(1.)), button, Modifiers::default());
            document.read_with(cx, |doc, _| assert!(doc.drag_position.is_none()));
        }
        cx.simulate_mouse_down(center, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(center + delta, None, Modifiers::default());
        document.update(cx, |doc, cx| {
            assert!(doc.drag_position.is_none());
            doc.reset_preview();
            let bounds = Bounds::new(point(px(30.), px(50.)), size(px(400.), px(300.)));
            doc.viewport = Some(bounds);
            assert_eq!(doc.plot_size(), Some(size(px(400.), px(200.))));
            doc.image = Some(Ok(image(10, 20)));
            assert_eq!(doc.plot_size(), Some(size(px(150.), px(300.))));
            doc.set_preview_zoom(3., None, cx);
            doc.pan_preview(point(px(5.), px(-10.)), cx);
            let anchor = bounds.center() + point(px(20.), px(50.));
            let before = anchor - bounds.center() - doc.pan;
            doc.set_preview_zoom(8., Some(anchor), cx);
            assert_eq!(doc.zoom, MAX_ZOOM);
            assert_eq!(anchor - bounds.center() - doc.pan, before * (4. / 3.));
            doc.pan_preview(point(px(500.), px(-500.)), cx);
            assert_eq!(doc.pan, point(px(100.), px(-450.)));
            doc.viewport = Some(Bounds::new(bounds.origin, size(px(500.), px(200.))));
            doc.clamp_pan();
            assert_eq!(doc.pan, point(px(0.), px(-300.)));
            doc.set_preview_zoom(0.25, None, cx);
            assert_eq!(doc.zoom, 1.);
            assert_eq!(doc.pan, Point::default());
            doc.set_preview_zoom(2., None, cx);
            doc.drag_position = Some(anchor);
            doc.select_page(0, cx);
            assert_eq!(doc.zoom, 1.);
            assert!(doc.drag_position.is_none());
            assert!(doc.plot_size().is_none());
        });
    }

    #[gpui::test]
    async fn test_workbench_cancel_hidden_design_close(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(register_serializable_item::<KiCadDocument>);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({"one.kicad_sch": ""})).await;
        let project = Project::test(fs, ["/root".as_ref()], cx).await;
        let path = project.read_with(cx, |project, cx| {
            project
                .project_path_for_absolute_path(Path::new("/root/one.kicad_sch"), cx)
                .unwrap()
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let (programming, ecad) = workspace.update_in(cx, |workspace, window, cx| {
            let programming = workspace.active_pane().clone();
            workspace.open_workbench_tab(&programming, window, cx);
            let ecad = workspace.active_pane().clone();
            workspace.choose_workbench(&ecad, WorkbenchKind::ElectricalCad, window, cx);
            (programming, ecad)
        });
        let item = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(path, None, true, window, cx)
            })
            .await
            .unwrap();
        let document = item.downcast::<KiCadDocument>().unwrap();
        document.update(cx, |document, cx| {
            document.dirty = true;
            cx.emit(());
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_workbench_tab(&ecad, programming.entity_id(), window, cx);
            workspace.close_workbench_tab(programming, ecad.entity_id(), window, cx);
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.active_pane(), &ecad);
            assert_eq!(workspace.center.panes().len(), 1);
            assert_eq!(
                ecad.read(cx).active_item().unwrap().item_id(),
                document.entity_id()
            );
            assert!(item.is_dirty(cx));
            assert!(!item.can_autosave(cx));
        });
    }

    #[test]
    fn test_workbench_rejects_missing_or_external_design() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let path = root.path().join("design.kicad_sch");
        assert!(checked_path(&path, root.path()).is_err());
        assert!(!path.exists());
        assert!(checked_path(outside.path(), root.path()).is_err());
        std::fs::write(&path, b"design").unwrap();
        assert_eq!(
            checked_path(&path, root.path()).unwrap(),
            path.canonicalize().unwrap()
        );
        #[cfg(unix)]
        {
            let alias = root.path().join("alias.kicad_sch");
            std::os::unix::fs::symlink(outside.path(), &alias).unwrap();
            assert!(checked_path(&alias, root.path()).is_err());
        }
    }
}
