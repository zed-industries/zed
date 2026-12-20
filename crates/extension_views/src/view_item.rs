use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use editor::{Editor, SelectionEffects, scroll::Autoscroll};
use extension_sidecar::{
    process::{SidecarClient, SidecarConfig, SidecarProcess},
    protocol::{
        HighlightRect, HostCommand, LinkTarget, Modifiers as ProtocolModifiers,
        MouseButton as ProtocolMouseButton, PageDimensions, TextBox, TilePayload, UiNode, UiTone,
        ViewEvent,
    },
    shm::read_shm_tile,
};
use file_icons::FileIcons;
use futures::{StreamExt as _, future::Either, future::select};
use gpui::{
    App, AppContext as _, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable,
    ImageSource, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    ParentElement, Pixels, Render, RenderImage, ScrollDelta, ScrollEvent, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, WeakEntity, Window,
    actions, canvas, div, img, point, px,
};
use language::{Bias, Point};
use parking_lot::Mutex;
use project::Project;
use smallvec::smallvec;
use theme::ActiveTheme;
use ui::{Icon, prelude::*};
use util::ResultExt as _;
use workspace::{
    OpenOptions, OpenVisible, Pane, Workspace,
    invalid_item_view::InvalidItemView,
    item::{Item, ItemEvent, ProjectItem},
};

use crate::chrome::{render_ui_node, tone_color};
use crate::document_item::{ExtensionDocumentEvent, ExtensionDocumentItem};
use crate::registry::{BusMessage, ExtensionViewRegistry, RegisteredCustomView};

const PAGE_GAP_PX: f32 = 16.0;
const PAGE_TOP_PADDING_PX: f32 = 16.0;
const DEFAULT_DPI: f32 = 144.0;

actions!(
    extension_views,
    [ZoomIn, ZoomOut, FitWidth, NextPage, PrevPage, Reload]
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionViewEvent {
    TitleChanged,
}

#[allow(dead_code)]
#[derive(Default)]
struct PageOverlays {
    highlights: Vec<HighlightRect>,
    text_boxes: Vec<TextBox>,
    links: Vec<LinkTarget>,
}

/// GPUI-native custom view pane backed by an extension sidecar process.
pub struct ExtensionViewItem {
    document_item: Option<Entity<ExtensionDocumentItem>>,
    project: Entity<Project>,
    workspace: Option<WeakEntity<Workspace>>,
    registered_view: RegisteredCustomView,
    uri: String,
    abs_path: Option<PathBuf>,
    title: SharedString,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    zoom: f32,
    toolbar: Option<UiNode>,
    sidebar: Option<UiNode>,
    status: Option<(String, UiTone)>,
    pages: Vec<PageDimensions>,
    tiles: HashMap<u32, Arc<RenderImage>>,
    overlays: HashMap<u32, PageOverlays>,
    page_bounds: Arc<Mutex<HashMap<u32, Bounds<Pixels>>>>,
    last_viewport_size: Arc<Mutex<(f32, f32)>>,
    _sidecar: Option<SidecarProcess>,
    sidecar_client: Option<SidecarClient>,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ExtensionViewEvent> for ExtensionViewItem {}

impl Focusable for ExtensionViewItem {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ExtensionViewItem {
    /// Creates a file-backed custom view for an [`ExtensionDocumentItem`].
    pub fn new(
        document_item: Entity<ExtensionDocumentItem>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (registered_view, abs_path, file_name) = {
            let item = document_item.read(cx);
            (
                item.registered_view().clone(),
                item.abs_path().clone(),
                item.file_name(),
            )
        };

        let uri = format!("file://{}", abs_path.display());
        let title: SharedString = registered_view
            .entry
            .title
            .clone()
            .map(|t| format!("{file_name} ({t})"))
            .unwrap_or(file_name)
            .into();

        let doc_subscription = cx.subscribe(&document_item, Self::on_document_event);

        let mut this = Self {
            document_item: Some(document_item),
            project,
            workspace: None,
            registered_view,
            uri,
            abs_path: Some(abs_path),
            title,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            zoom: 1.0,
            toolbar: None,
            sidebar: None,
            status: None,
            pages: Vec::new(),
            tiles: HashMap::default(),
            overlays: HashMap::default(),
            page_bounds: Arc::new(Mutex::new(HashMap::default())),
            last_viewport_size: Arc::new(Mutex::new((0.0, 0.0))),
            _sidecar: None,
            sidecar_client: None,
            _tasks: Vec::new(),
            _subscriptions: vec![doc_subscription],
        };

        this.start_sidecar(window, cx);
        this
    }

    /// Opens a virtual-URI custom view (e.g. `typst-preview:///path/to/doc.typ`).
    pub fn open_virtual(
        view_id: &str,
        uri: String,
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<Self>> {
        let registry = ExtensionViewRegistry::try_global(cx)
            .context("ExtensionViewRegistry is not initialized")?;
        let registered_view = registry
            .get_view_by_id(view_id)
            .or_else(|| registry.match_uri_scheme(&uri))
            .ok_or_else(|| anyhow!("no registered custom view for view_id '{view_id}' or uri '{uri}'"))?;

        let abs_path = uri_to_path(&uri);
        let title: SharedString = registered_view
            .entry
            .title
            .clone()
            .or_else(|| {
                abs_path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(|name| format!("{name} Preview"))
            })
            .unwrap_or_else(|| view_id.to_string())
            .into();

        Ok(cx.new(|cx| {
            let mut this = Self {
                document_item: None,
                project,
                workspace: Some(workspace),
                registered_view,
                uri,
                abs_path,
                title,
                focus_handle: cx.focus_handle(),
                scroll_handle: ScrollHandle::new(),
                zoom: 1.0,
                toolbar: None,
                sidebar: None,
                status: None,
                pages: Vec::new(),
                tiles: HashMap::default(),
                overlays: HashMap::default(),
                page_bounds: Arc::new(Mutex::new(HashMap::default())),
                last_viewport_size: Arc::new(Mutex::new((0.0, 0.0))),
                _sidecar: None,
                sidecar_client: None,
                _tasks: Vec::new(),
                _subscriptions: Vec::new(),
            };
            this.start_sidecar(window, cx);
            this
        }))
    }

    /// Sends a [`ViewEvent`] to the view's running sidecar process, if any.
    pub fn send_view_event(&self, event: &ViewEvent) {
        if let Some(client) = &self.sidecar_client {
            if let Err(err) = client.send_view_event(event) {
                log::warn!(
                    "failed to send view event to sidecar for '{}': {err:#}",
                    self.registered_view.view_id
                );
            }
        }
    }

    pub fn view_id(&self) -> &str {
        self.registered_view.view_id.as_ref()
    }

    pub fn extension_id(&self) -> Arc<str> {
        self.registered_view.extension_id()
    }

    pub fn uri(&self) -> &str {
        &self.uri
    }

    fn on_document_event(
        &mut self,
        _item: Entity<ExtensionDocumentItem>,
        event: &ExtensionDocumentEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            ExtensionDocumentEvent::FileChanged => {
                self.send_view_event(&ViewEvent::Reload);
            }
            ExtensionDocumentEvent::TitleChanged => {
                cx.emit(ExtensionViewEvent::TitleChanged);
                cx.notify();
            }
        }
    }

    fn start_sidecar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sidecar_entry) = self.registered_view.sidecar_entry.as_ref() else {
            return;
        };

        let work_dir = self.registered_view.extension.work_dir();
        let Some(binary_path) =
            ExtensionViewRegistry::resolve_sidecar_binary(sidecar_entry, work_dir.as_ref())
        else {
            let msg = format!(
                "Sidecar binary '{}' not found for view '{}'",
                sidecar_entry.binary.as_deref().unwrap_or("<unnamed>"),
                self.registered_view.view_id
            );
            log::warn!("{msg}");
            self.status = Some((msg, UiTone::Warning));
            return;
        };

        let mut config = SidecarConfig::new(binary_path).args(sidecar_entry.args.iter().cloned());
        if let Some(parent) = self.abs_path.as_ref().and_then(|p| p.parent())
            && parent.is_dir()
        {
            config = config.cwd(parent);
        }

        let mut process = match SidecarProcess::spawn(config) {
            Ok(process) => process,
            Err(err) => {
                let msg = format!("Failed to start sidecar: {err:#}");
                log::error!("{msg}");
                self.status = Some((msg, UiTone::Error));
                return;
            }
        };

        let client = process.client();
        let host_commands_rx = process.take_host_commands();

        let open_event = ViewEvent::Open {
            uri: self.uri.clone(),
            path: self
                .abs_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
        };
        if let Err(err) = client.send_view_event(&open_event) {
            log::warn!("failed to send initial ViewEvent::Open: {err:#}");
        }

        let bus_rx = ExtensionViewRegistry::try_global(cx)
            .map(|registry| registry.bus().subscribe(Some(self.extension_id().to_string())));

        self.sidecar_client = Some(client.clone());
        self._sidecar = Some(process);

        if let Some(mut host_commands_rx) = host_commands_rx {
            let task = cx.spawn_in(window, async move |this, cx| {
                let mut bus_rx = bus_rx;
                loop {
                    if let Some(bus) = bus_rx.as_mut() {
                        match select(host_commands_rx.next(), bus.next()).await {
                            Either::Left((Some(command), _)) => {
                                if this
                                    .update_in(cx, |view, window, cx| {
                                        view.handle_host_command(command, window, cx);
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Either::Left((None, _)) => break,
                            Either::Right((Some(bus_msg), _)) => {
                                let event = ViewEvent::ExtensionMessage {
                                    from_extension: bus_msg.from_extension,
                                    method: bus_msg.method,
                                    params: bus_msg.params,
                                };
                                let _ = client.send_view_event(&event);
                            }
                            Either::Right((None, _)) => {
                                bus_rx = None;
                            }
                        }
                    } else {
                        match host_commands_rx.next().await {
                            Some(command) => {
                                if this
                                    .update_in(cx, |view, window, cx| {
                                        view.handle_host_command(command, window, cx);
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                }
            });
            self._tasks.push(task);
        }
    }

    fn handle_host_command(
        &mut self,
        command: HostCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            HostCommand::SetTitle { title } => {
                self.title = title.into();
                cx.emit(ExtensionViewEvent::TitleChanged);
                cx.notify();
            }
            HostCommand::SetChrome {
                toolbar,
                sidebar,
                status,
            } => {
                self.toolbar = toolbar;
                self.sidebar = sidebar;
                if let Some(status_text) = status {
                    self.status = Some((status_text, UiTone::Default));
                }
                cx.notify();
            }
            HostCommand::SetPages {
                pages,
                preserve_scroll,
            } => {
                let saved_offset = self.scroll_handle.offset();
                let page_indices: Vec<u32> = pages.iter().map(|p| p.page).collect();
                let dimensions_changed = self.pages != pages;
                if dimensions_changed {
                    self.pages = pages;
                }
                if preserve_scroll {
                    self.scroll_handle.set_offset(saved_offset);
                } else {
                    self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
                    if !page_indices.is_empty() {
                        let request_pages: Vec<u32> = page_indices.into_iter().take(16).collect();
                        self.send_view_event(&ViewEvent::RequestTiles {
                            pages: request_pages,
                            dpi: DEFAULT_DPI * self.zoom,
                        });
                    }
                }
                if dimensions_changed || !preserve_scroll {
                    cx.notify();
                }
            }
            HostCommand::SetTile { page, dpi, tile } => {
                if dpi > 0.0 {
                    let next_zoom = (dpi / DEFAULT_DPI).clamp(0.25, 4.0);
                    if (next_zoom - self.zoom).abs() > 0.005 {
                        // Scale scroll offset proportionally so the viewport stays anchored
                        // to the same document position when zooming.
                        let ratio = next_zoom / self.zoom.max(0.01);
                        let offset = self.scroll_handle.offset();
                        self.zoom = next_zoom;
                        self.scroll_handle
                            .set_offset(point(offset.x * ratio, offset.y * ratio));
                    }
                }
                match decode_tile_to_render_image(&tile) {
                    Ok(render_image) => {
                        if let Some(previous) = self.tiles.insert(page, render_image) {
                            window.drop_image(previous).log_err();
                        }
                        cx.notify();
                    }
                    Err(err) => {
                        log::warn!("failed to decode tile for page {page}: {err:#}");
                    }
                }
            }
            HostCommand::SetOverlays {
                page,
                highlights,
                text_boxes,
                links,
            } => {
                self.overlays.insert(
                    page,
                    PageOverlays {
                        highlights,
                        text_boxes,
                        links,
                    },
                );
                cx.notify();
            }
            HostCommand::ScrollTo {
                page,
                x_pt: _,
                y_pt,
            } => {
                let cur_x = self.scroll_handle.offset().x;
                let target_y = self.page_y_offset(page) + y_pt * self.zoom;
                self.scroll_handle
                    .set_offset(point(cur_x, px(-target_y.max(0.0))));
                cx.notify();
            }
            HostCommand::OpenLocation {
                path,
                line,
                column,
                focus,
            } => {
                if let Some(workspace) = self.workspace.clone() {
                    open_location_in_workspace(workspace, PathBuf::from(path), line, column, focus, window, cx);
                }
            }
            HostCommand::OpenCustomView {
                view_id,
                uri,
                split,
            } => {
                if let Some(workspace) = self.workspace.clone() {
                    open_custom_view_in_workspace(workspace, view_id, uri, split, window, cx);
                }
            }
            HostCommand::EmitExtensionMessage {
                target_extension,
                method,
                params,
            } => {
                if let Some(registry) = ExtensionViewRegistry::try_global(cx) {
                    registry.bus().publish(BusMessage {
                        from_extension: self.extension_id().to_string(),
                        target_extension,
                        method,
                        params,
                    });
                }
            }
            HostCommand::SendLspRequest {
                language_server,
                method,
                params,
            } => {
                send_lsp_request_in_project(&self.project, &language_server, &method, params, cx);
            }
            HostCommand::ShowStatus { message, tone } => {
                self.status = Some((message, tone));
                cx.notify();
            }
        }
    }

    fn page_y_offset(&self, target_page: u32) -> f32 {
        let mut y = PAGE_TOP_PADDING_PX;
        for page in &self.pages {
            if page.page == target_page {
                return y;
            }
            y += page.height_pt * self.zoom + PAGE_GAP_PX;
        }
        y
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = &event.keystroke.modifiers;
        let primary_modifier = modifiers.control || modifiers.platform;
        let no_extra_modifiers = !modifiers.alt && !modifiers.function;

        let action_id = match event.keystroke.key.as_str() {
            "=" | "+" if primary_modifier && no_extra_modifiers => Some("zoom_in"),
            "-" if primary_modifier && no_extra_modifiers && !modifiers.shift => Some("zoom_out"),
            "0" if primary_modifier && no_extra_modifiers && !modifiers.shift => Some("fit_width"),
            "pagedown"
                if !primary_modifier
                    && !modifiers.alt
                    && !modifiers.shift
                    && !modifiers.function =>
            {
                Some("next_page")
            }
            "pageup"
                if !primary_modifier
                    && !modifiers.alt
                    && !modifiers.shift
                    && !modifiers.function =>
            {
                Some("prev_page")
            }
            _ => None,
        };

        if let Some(id) = action_id {
            self.send_view_event(&ViewEvent::UiAction {
                id: id.to_string(),
                value: None,
            });
            cx.stop_propagation();
        }
    }

    fn handle_page_mouse_down(
        &mut self,
        page: u32,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bounds = self.page_bounds.lock().get(&page).copied();
        let (x_pt, y_pt) = if let Some(bounds) = bounds {
            let local_x = f32::from(event.position.x - bounds.origin.x).max(0.0);
            let local_y = f32::from(event.position.y - bounds.origin.y).max(0.0);
            let scale = self.zoom.max(0.01);
            (local_x / scale, local_y / scale)
        } else {
            (0.0, 0.0)
        };

        let modifiers = ProtocolModifiers {
            shift: event.modifiers.shift,
            control: event.modifiers.control,
            alt: event.modifiers.alt,
            command: event.modifiers.platform,
        };
        let button = match event.button {
            MouseButton::Left => ProtocolMouseButton::Left,
            MouseButton::Middle => ProtocolMouseButton::Middle,
            MouseButton::Right => ProtocolMouseButton::Right,
            _ => ProtocolMouseButton::Left,
        };

        self.send_view_event(&ViewEvent::Click {
            page,
            x_pt,
            y_pt,
            modifiers,
            button,
        });
        cx.notify();
    }
}

impl Render for ExtensionViewItem {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg_color = theme.colors().editor_background;
        let border_color = theme.colors().border_variant;
        let surface_bg = theme.colors().surface_background;

        let sidecar_client = self.sidecar_client.clone();
        let on_action: Arc<dyn Fn(String, Option<String>, &mut Window, &mut App) + Send + Sync> =
            Arc::new(move |id, value, _window, _cx| {
                if let Some(client) = &sidecar_client {
                    let _ = client.send_view_event(&ViewEvent::UiAction { id, value });
                }
            });

        let toolbar_element = self.toolbar.as_ref().map(|toolbar| {
            div()
                .w_full()
                .px_3()
                .py_1p5()
                .border_b_1()
                .border_color(border_color)
                .bg(surface_bg)
                .child(render_ui_node(toolbar, Arc::clone(&on_action), cx))
        });

        let sidebar_element = self.sidebar.as_ref().map(|sidebar| {
            div()
                .w(px(220.0))
                .h_full()
                .p_2()
                .border_r_1()
                .border_color(border_color)
                .bg(surface_bg)
                .child(render_ui_node(sidebar, Arc::clone(&on_action), cx))
        });

        let mut pages_column = div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(PAGE_GAP_PX))
            .py(px(PAGE_TOP_PADDING_PX))
            .px_4()
            .w_full();

        if self.pages.is_empty() {
            pages_column = pages_column.child(
                div()
                    .py_8()
                    .text_sm()
                    .text_color(theme.colors().text_muted)
                    .child("Loading document…"),
            );
        } else {
            for page_dim in &self.pages {
                let page_num = page_dim.page;
                let width_px = px(page_dim.width_pt * self.zoom);
                let height_px = px(page_dim.height_pt * self.zoom);
                let tile = self.tiles.get(&page_num).cloned();
                let highlights = self
                    .overlays
                    .get(&page_num)
                    .map(|ov| ov.highlights.clone())
                    .unwrap_or_default();
                let page_bounds_ref = Arc::clone(&self.page_bounds);

                let mut page_box = div()
                    .id(("ext-view-page", page_num as usize))
                    .relative()
                    .w(width_px)
                    .h(height_px)
                    .bg(gpui::white())
                    .border_1()
                    .border_color(border_color)
                    .overflow_hidden()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event, window, cx| {
                            this.handle_page_mouse_down(page_num, event, window, cx);
                        }),
                    )
                    .child(
                        canvas(
                            move |bounds, _window, _cx| {
                                page_bounds_ref.lock().insert(page_num, bounds);
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    );

                if let Some(render_image) = tile {
                    page_box = page_box.child(
                        img(ImageSource::Render(render_image))
                            .id(("ext-view-tile", page_num as usize))
                            .size_full(),
                    );
                } else {
                    page_box = page_box.child(
                        div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(theme.colors().text_muted)
                            .child(format!("Page {}", page_num + 1)),
                    );
                }

                for hl in highlights {
                    let color = tone_color(hl.tone, cx).opacity(hl.opacity.clamp(0.0, 1.0));
                    page_box = page_box.child(
                        div()
                            .absolute()
                            .left(px(hl.x_pt * self.zoom))
                            .top(px(hl.y_pt * self.zoom))
                            .w(px(hl.width_pt * self.zoom))
                            .h(px(hl.height_pt * self.zoom))
                            .bg(color)
                            .rounded_xs(),
                    );
                }

                pages_column = pages_column.child(page_box);
            }
        }

        let status_bar = self.status.as_ref().map(|(message, tone)| {
            div()
                .w_full()
                .px_3()
                .py_1()
                .border_t_1()
                .border_color(border_color)
                .bg(surface_bg)
                .text_xs()
                .text_color(tone_color(*tone, cx))
                .child(message.clone())
        });

        div()
            .track_focus(&self.focus_handle(cx))
            .key_context("ExtensionView")
            .on_action(cx.listener(|this, _: &ZoomIn, _window, _cx| {
                this.send_view_event(&ViewEvent::UiAction {
                    id: "zoom_in".to_owned(),
                    value: None,
                });
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _window, _cx| {
                this.send_view_event(&ViewEvent::UiAction {
                    id: "zoom_out".to_owned(),
                    value: None,
                });
            }))
            .on_action(cx.listener(|this, _: &FitWidth, _window, _cx| {
                this.send_view_event(&ViewEvent::UiAction {
                    id: "fit_width".to_owned(),
                    value: None,
                });
            }))
            .on_action(cx.listener(|this, _: &NextPage, _window, _cx| {
                this.send_view_event(&ViewEvent::UiAction {
                    id: "next_page".to_owned(),
                    value: None,
                });
            }))
            .on_action(cx.listener(|this, _: &PrevPage, _window, _cx| {
                this.send_view_event(&ViewEvent::UiAction {
                    id: "prev_page".to_owned(),
                    value: None,
                });
            }))
            .on_action(cx.listener(|this, _: &Reload, _window, _cx| {
                this.send_view_event(&ViewEvent::Reload);
            }))
            .on_key_down(cx.listener(Self::handle_key_down))
            .size_full()
            .flex()
            .flex_col()
            .bg(bg_color)
            .children(toolbar_element)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_row()
                    .children(sidebar_element)
                    .child({
                        let viewport_size_ref = Arc::clone(&self.last_viewport_size);
                        let resize_client = self.sidecar_client.clone();
                        div()
                            .id("extension-view-viewport")
                            .relative()
                            .flex_1()
                            .h_full()
                            .overflow_scroll()
                            .track_scroll(&self.scroll_handle)
                            .on_scroll(cx.listener(
                                |this, event: &ScrollEvent, _window, cx| {
                                    if !(event.modifiers.control || event.modifiers.platform) {
                                        return;
                                    }
                                    let delta_y = match event.delta {
                                        ScrollDelta::Lines(lines) => lines.y,
                                        ScrollDelta::Pixels(pixels) => f32::from(pixels.y),
                                    };
                                    if delta_y > 0.0 {
                                        this.send_view_event(&ViewEvent::UiAction {
                                            id: "zoom_in".to_owned(),
                                            value: None,
                                        });
                                        cx.stop_propagation();
                                    } else if delta_y < 0.0 {
                                        this.send_view_event(&ViewEvent::UiAction {
                                            id: "zoom_out".to_owned(),
                                            value: None,
                                        });
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .child(
                                canvas(
                                    move |bounds, window, _cx| {
                                        let width_px = f32::from(bounds.size.width);
                                        let height_px = f32::from(bounds.size.height);
                                        let mut prev = viewport_size_ref.lock();
                                        if (prev.0 - width_px).abs() > 2.0
                                            || (prev.1 - height_px).abs() > 2.0
                                        {
                                            *prev = (width_px, height_px);
                                            if let Some(client) = &resize_client {
                                                let _ = client.send_view_event(&ViewEvent::Resize {
                                                    width_px,
                                                    height_px,
                                                    scale_factor: window.scale_factor(),
                                                });
                                            }
                                        }
                                    },
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .inset_0(),
                            )
                            .child(pages_column)
                    }),
            )
            .children(status_bar)
    }
}

impl Item for ExtensionViewItem {
    type Event = ExtensionViewEvent;

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        match event {
            ExtensionViewEvent::TitleChanged => {
                f(ItemEvent::UpdateTab);
            }
        }
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.workspace = Some(workspace.weak_handle());
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        if let Some(doc_item) = &self.document_item {
            f(doc_item.entity_id(), doc_item.read(cx));
        }
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        self.title.clone()
    }

    fn tab_tooltip_text(&self, _cx: &App) -> Option<SharedString> {
        if let Some(abs_path) = &self.abs_path {
            Some(abs_path.to_string_lossy().into_owned().into())
        } else {
            Some(self.uri.clone().into())
        }
    }

    fn tab_icon(&self, _window: &Window, cx: &App) -> Option<Icon> {
        let path = self.abs_path.as_ref()?;
        FileIcons::get_icon(path, cx).map(Icon::from_path)
    }

    fn can_split(&self) -> bool {
        false
    }

    fn buffer_kind(&self, _cx: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }
}

impl ProjectItem for ExtensionViewItem {
    type Item = ExtensionDocumentItem;

    fn for_project_item(
        project: Entity<Project>,
        _pane: Option<&Pane>,
        item: Entity<Self::Item>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self
    where
        Self: Sized,
    {
        Self::new(item, project, window, cx)
    }

    fn for_broken_project_item(
        abs_path: &Path,
        is_local: bool,
        e: &anyhow::Error,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<InvalidItemView>
    where
        Self: Sized,
    {
        Some(InvalidItemView::new(abs_path, is_local, e, window, cx))
    }
}

/// Decodes a [`TilePayload`] into a GPUI [`RenderImage`].
pub(crate) fn decode_tile_to_render_image(tile: &TilePayload) -> Result<Arc<RenderImage>> {
    let mut rgba = match tile {
        TilePayload::SharedMemory {
            path,
            offset,
            len,
            width,
            height,
        } => {
            let bytes = read_shm_tile(path, *offset, *len)?;
            image::RgbaImage::from_raw(*width, *height, bytes)
                .context("shared memory tile dimensions do not match RGBA buffer length")?
        }
        TilePayload::InlineRgbaBase64 { width, height, .. } => {
            let bytes = tile
                .decode_inline_bytes()?
                .context("expected inline RGBA bytes")?;
            image::RgbaImage::from_raw(*width, *height, bytes)
                .context("inline RGBA tile dimensions do not match buffer length")?
        }
        TilePayload::InlinePngBase64 { .. } => {
            let png_bytes = tile
                .decode_inline_bytes()?
                .context("expected inline PNG bytes")?;
            image::load_from_memory(&png_bytes)
                .context("failed to decode inline PNG tile")?
                .to_rgba8()
        }
    };

    // GPUI uploads RenderImage frames as BGRA8 textures.
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }

    Ok(Arc::new(RenderImage::new(smallvec![image::Frame::new(
        rgba
    )])))
}

/// Opens a file in `workspace` and jumps to `(line, column)` (1-based).
pub(crate) fn open_location_in_workspace(
    workspace: WeakEntity<Workspace>,
    abs_path: PathBuf,
    line: u32,
    column: u32,
    focus: bool,
    window: &mut Window,
    cx: &mut App,
) {
    window
        .spawn(cx, async move |cx| {
            let opened = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_paths(
                        vec![abs_path],
                        OpenOptions {
                            visible: Some(OpenVisible::All),
                            ..Default::default()
                        },
                        None,
                        window,
                        cx,
                    )
                })?
                .await;

            if let Some(Some(Ok(item))) = opened.first()
                && let Some(editor) = item.downcast::<Editor>().map(|editor| editor.downgrade())
            {
                let row = line.saturating_sub(1);
                let col = column.saturating_sub(1);
                editor.update_in(cx, |editor, window, cx| {
                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                    let target = snapshot.clip_point(Point::new(row, col), Bias::Left);
                    let anchor = snapshot.anchor_before(target);
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()).unfold(),
                        window,
                        cx,
                        |s| s.select_anchor_ranges([anchor..anchor]),
                    );
                    if focus {
                        editor.focus_handle(cx).focus(window, cx);
                    }
                    cx.notify();
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

/// Opens an [`ExtensionViewItem`] for `(view_id, uri)` in `workspace`, optionally split to the side.
pub(crate) fn open_custom_view_in_workspace(
    workspace: WeakEntity<Workspace>,
    view_id: String,
    uri: String,
    split: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace_entity) = workspace.upgrade() else {
        return;
    };
    workspace_entity.update(cx, |workspace, cx| {
        let project = workspace.project().clone();
        let workspace_weak = workspace.weak_handle();
        let active_pane = workspace.active_pane().clone();
        let target_pane = if split {
            workspace.adjacent_pane_of(&active_pane, window, cx)
        } else {
            active_pane
        };

        // Reuse an already-open view with the same view_id and uri in the target pane.
        let existing_idx = {
            let pane = target_pane.read(cx);
            pane.items_of_type::<ExtensionViewItem>()
                .find(|view| {
                    let v = view.read(cx);
                    v.view_id() == view_id && v.uri() == uri
                })
                .and_then(|view| pane.index_for_item(&view))
        };

        if let Some(idx) = existing_idx {
            target_pane.update(cx, |pane, cx| {
                pane.activate_item(idx, true, !split, window, cx);
            });
            return;
        }

        match ExtensionViewItem::open_virtual(&view_id, uri, project, workspace_weak, window, cx) {
            Ok(view) => {
                target_pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(view), true, !split, None, window, cx);
                });
            }
            Err(err) => {
                log::warn!("failed to open custom view '{view_id}': {err:#}");
            }
        }
    });
}

/// Executes an LSP request (currently `workspace/executeCommand`) against a running language server.
pub(crate) fn send_lsp_request_in_project(
    project: &Entity<Project>,
    language_server: &str,
    method: &str,
    params: serde_json::Value,
    cx: &mut App,
) {
    if method != "workspace/executeCommand" {
        log::debug!(
            "ignoring unsupported extension LSP request method '{method}' for server '{language_server}'"
        );
        return;
    }

    let Some(command) = params
        .get("command")
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned)
    else {
        log::warn!("workspace/executeCommand missing 'command' field in params");
        return;
    };

    let arguments = params
        .get("arguments")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();

    let server_id = project
        .read(cx)
        .language_server_statuses(cx)
        .find(|(_, status)| status.name.0.as_ref().eq_ignore_ascii_case(language_server))
        .map(|(id, _)| id);

    let Some(server_id) = server_id else {
        log::debug!(
            "no running language server named '{language_server}' for command '{command}'"
        );
        return;
    };

    let lsp_store = project.read(cx).lsp_store();
    let task = lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.execute_lsp_command(server_id, command.clone(), arguments, cx)
    });

    cx.spawn(async move |_cx| {
        if let Err(err) = task.await {
            log::warn!("extension LSP command '{command}' failed: {err:#}");
        }
    })
    .detach();
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    if let Some(rest) = uri.strip_prefix("file://") {
        return Some(PathBuf::from(rest));
    }
    let (_, rest) = uri.split_once("://")?;
    if rest.starts_with('/') {
        Some(PathBuf::from(rest))
    } else {
        None
    }
}
