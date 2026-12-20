//! Zed PDF viewer sidecar speaking the generic `extension_sidecar` JSON-RPC 2.0 protocol.
//!
//! Reads [`ViewEvent`] notifications (and optional requests) from stdin and emits
//! [`HostCommand`] notifications to stdout, transferring rendered RGBA8 page tiles
//! through [`ShmTileWriter`].

pub mod backend;

use crate::backend::PdfBackend;
use anyhow::{Context as _, Result};
use extension_sidecar::{
    HOST_COMMAND_METHOD, HighlightRect, HostCommand, JsonRpcError, JsonRpcMessage,
    JsonRpcNotification, JsonRpcResponse, PageDimensions, ShmTileWriter, TextBox, UiAlign, UiNode,
    UiTone, VIEW_EVENT_METHOD, ViewEvent, error_codes,
};
use serde_json::json;
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Base rasterization DPI at 100% zoom (`scale = 1.0`).
pub const BASE_DPI: f32 = 144.0;
/// Minimum supported zoom factor.
pub const MIN_SCALE: f32 = 0.25;
/// Maximum supported zoom factor.
pub const MAX_SCALE: f32 = 4.0;
/// Minimum physical rasterization DPI passed to the PDF backend.
const MIN_RENDER_DPI: f32 = 72.0;
/// Maximum physical rasterization DPI passed to the PDF backend.
const MAX_RENDER_DPI: f32 = 432.0;
/// Maximum number of concurrent page-rendering worker threads.
const MAX_PARALLEL_RENDERS: usize = 4;
/// Zoom increment/decrement applied by toolbar `+` / `-` buttons.
pub const ZOOM_STEP: f32 = 0.25;
/// Number of initial pages pre-rendered immediately upon opening a PDF.
const INITIAL_PREFETCH_PAGES: u32 = 3;
/// Default opacity for search highlights.
const SEARCH_HIGHLIGHT_OPACITY: f32 = 0.4;
/// Default opacity for SyncTeX / forward-search highlights.
const EXTENSION_HIGHLIGHT_OPACITY: f32 = 0.35;
/// Pulse duration in milliseconds for extension-driven highlights.
const EXTENSION_HIGHLIGHT_PULSE_MS: u32 = 1500;

/// Stateful PDF viewer sidecar session parameterized by a [`PdfBackend`].
pub struct PdfSidecarSession<B: PdfBackend> {
    backend: B,
    shm: ShmTileWriter,
    current_path: Option<PathBuf>,
    current_uri: Option<String>,
    pages: Vec<PageDimensions>,
    scale: f32,
    active_page: u32,
    viewport_width_px: Option<f32>,
    scale_factor: f32,
    search_query: String,
    search_matches: Vec<HighlightRect>,
    text_boxes_cache: HashMap<u32, Vec<TextBox>>,
    visible_pages: BTreeSet<u32>,
}

impl<B: PdfBackend> PdfSidecarSession<B> {
    /// Creates a new session using the default shared-memory tile directory.
    pub fn new(backend: B) -> Result<Self> {
        let shm = ShmTileWriter::new()?;
        Ok(Self::with_shm_writer(backend, shm))
    }

    /// Creates a new session with an explicit [`ShmTileWriter`] (useful in tests).
    pub fn with_shm_writer(backend: B, shm: ShmTileWriter) -> Self {
        Self {
            backend,
            shm,
            current_path: None,
            current_uri: None,
            pages: Vec::new(),
            scale: 1.0,
            active_page: 1,
            viewport_width_px: None,
            scale_factor: 2.0,
            search_query: String::new(),
            search_matches: Vec::new(),
            text_boxes_cache: HashMap::new(),
            visible_pages: BTreeSet::new(),
        }
    }

    /// Returns the currently loaded PDF path, if any.
    pub fn current_path(&self) -> Option<&Path> {
        self.current_path.as_deref()
    }

    /// Returns the currently loaded page dimensions.
    pub fn pages(&self) -> &[PageDimensions] {
        &self.pages
    }

    /// Returns the current zoom scale (`1.0` = 100%).
    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// Returns the effective rasterization DPI (`144.0 * scale`).
    pub fn current_dpi(&self) -> f32 {
        BASE_DPI * self.scale
    }

    /// Returns the 1-indexed active page.
    pub fn active_page(&self) -> u32 {
        self.active_page
    }

    /// Returns the current search query.
    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    /// Returns the current search highlight matches.
    pub fn search_matches(&self) -> &[HighlightRect] {
        &self.search_matches
    }

    /// Handles a single [`ViewEvent`] and returns the resulting [`HostCommand`]s.
    pub fn handle_event(&mut self, event: ViewEvent) -> Vec<HostCommand> {
        match event {
            ViewEvent::Open { uri, path } => self.handle_open(uri, path),
            ViewEvent::Reload => self.handle_reload(),
            ViewEvent::Resize {
                width_px,
                height_px: _,
                scale_factor,
            } => {
                self.viewport_width_px = Some(width_px);
                if scale_factor.is_finite() {
                    self.scale_factor = scale_factor.clamp(1.0, 3.0);
                }
                Vec::new()
            }
            ViewEvent::RequestTiles { pages, dpi } => self.handle_request_tiles(pages, dpi),
            ViewEvent::Zoom { scale } => self.handle_zoom(scale),
            ViewEvent::Click {
                page,
                x_pt,
                y_pt,
                modifiers,
                button: _,
            } => {
                if modifiers.control || modifiers.command {
                    let path_value = self
                        .current_path
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned());
                    vec![HostCommand::EmitExtensionMessage {
                        target_extension: None,
                        method: "pdf.clicked".to_owned(),
                        params: json!({
                            "path": path_value,
                            "page": page,
                            "x_pt": x_pt,
                            "y_pt": y_pt,
                        }),
                    }]
                } else {
                    Vec::new()
                }
            }
            ViewEvent::UiAction { id, value } => self.handle_ui_action(&id, value),
            ViewEvent::Search { query } => self.handle_search(query),
            ViewEvent::EditorEvent { .. } => Vec::new(),
            ViewEvent::ExtensionMessage {
                from_extension: _,
                method,
                params,
            } => self.handle_extension_message(&method, params),
            ViewEvent::RunCommand { .. } => Vec::new(),
        }
    }

    fn handle_open(&mut self, uri: String, path: Option<String>) -> Vec<HostCommand> {
        let Some(resolved_path) = path
            .map(PathBuf::from)
            .or_else(|| path_from_file_uri(&uri))
        else {
            return vec![HostCommand::ShowStatus {
                message: format!("Cannot resolve PDF file path from URI `{uri}`"),
                tone: UiTone::Error,
            }];
        };

        let pages = match self.backend.page_dimensions(&resolved_path) {
            Ok(pages) => pages,
            Err(err) => {
                return vec![HostCommand::ShowStatus {
                    message: format!("Failed to open PDF: {err}"),
                    tone: UiTone::Error,
                }];
            }
        };

        self.shm.clear();
        self.text_boxes_cache.clear();
        self.search_query.clear();
        self.search_matches.clear();
        self.visible_pages.clear();

        let title = resolved_path
            .file_name()
            .and_then(|name| name.to_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| "PDF Viewer".to_owned());

        self.current_path = Some(resolved_path);
        self.current_uri = Some(uri);
        self.pages = pages;
        self.scale = 1.0;
        self.active_page = 1;

        let mut commands = vec![
            HostCommand::SetTitle { title },
            HostCommand::SetPages {
                pages: self.pages.clone(),
                preserve_scroll: false,
            },
            self.build_chrome_command(),
        ];

        let initial_count = INITIAL_PREFETCH_PAGES.min(self.pages.len() as u32);
        let initial_pages: Vec<u32> = (1..=initial_count).collect();
        for &page in &initial_pages {
            self.visible_pages.insert(page);
        }
        let dpi = self.current_dpi();
        self.render_pages_and_overlays(&initial_pages, dpi, &mut commands);

        commands
    }

    fn handle_reload(&mut self) -> Vec<HostCommand> {
        let Some(path) = self.current_path.clone() else {
            return vec![HostCommand::ShowStatus {
                message: "No PDF document is currently open".to_owned(),
                tone: UiTone::Warning,
            }];
        };

        let pages = match self.backend.page_dimensions(&path) {
            Ok(pages) => pages,
            Err(err) => {
                return vec![HostCommand::ShowStatus {
                    message: format!("Failed to reload PDF: {err}"),
                    tone: UiTone::Error,
                }];
            }
        };

        self.shm.clear();
        self.text_boxes_cache.clear();
        self.pages = pages;

        let total_pages = self.pages.len() as u32;
        if total_pages == 0 {
            self.active_page = 1;
            self.visible_pages.clear();
        } else {
            self.active_page = self.active_page.clamp(1, total_pages);
            self.visible_pages.retain(|&p| p >= 1 && p <= total_pages);
        }

        if !self.search_query.is_empty() {
            let query = self.search_query.clone();
            self.recompute_search_matches(&query);
        }

        let mut commands = vec![
            HostCommand::SetPages {
                pages: self.pages.clone(),
                preserve_scroll: true,
            },
            self.build_chrome_command(),
        ];

        let pages_to_render = self.pages_to_rerender();
        let dpi = self.current_dpi();
        self.render_pages_and_overlays(&pages_to_render, dpi, &mut commands);

        commands
    }

    fn handle_request_tiles(&mut self, pages: Vec<u32>, dpi: f32) -> Vec<HostCommand> {
        let total_pages = self.pages.len() as u32;
        if self.current_path.is_none() || total_pages == 0 {
            return Vec::new();
        }

        let effective_dpi = if dpi.is_finite() && dpi > 0.0 {
            dpi
        } else {
            self.current_dpi()
        };

        let valid_pages: Vec<u32> = pages
            .into_iter()
            .filter(|&p| p >= 1 && p <= total_pages)
            .collect();

        if valid_pages.is_empty() {
            return Vec::new();
        }

        self.visible_pages = valid_pages.iter().copied().collect();

        let mut commands = Vec::new();
        if let Some(&first_page) = valid_pages.first() {
            if self.active_page != first_page {
                self.active_page = first_page;
                commands.push(self.build_chrome_command());
            }
        }

        self.render_pages_and_overlays(&valid_pages, effective_dpi, &mut commands);

        commands
    }

    fn handle_zoom(&mut self, scale: f32) -> Vec<HostCommand> {
        let clamped = scale.clamp(MIN_SCALE, MAX_SCALE);
        self.scale = clamped;

        let mut commands = vec![self.build_chrome_command()];
        if self.current_path.is_some() && !self.pages.is_empty() {
            let pages_to_render = self.pages_to_rerender();
            let dpi = self.current_dpi();
            self.render_pages_and_overlays(&pages_to_render, dpi, &mut commands);
        }
        commands
    }

    fn handle_ui_action(&mut self, id: &str, value: Option<String>) -> Vec<HostCommand> {
        let total_pages = self.pages.len() as u32;
        match id {
            "prev_page" => {
                if total_pages > 0 && self.active_page > 1 {
                    self.active_page -= 1;
                    vec![
                        self.build_chrome_command(),
                        HostCommand::ScrollTo {
                            page: self.active_page,
                            x_pt: 0.0,
                            y_pt: 0.0,
                        },
                    ]
                } else {
                    Vec::new()
                }
            }
            "next_page" => {
                if total_pages > 0 && self.active_page < total_pages {
                    self.active_page += 1;
                    vec![
                        self.build_chrome_command(),
                        HostCommand::ScrollTo {
                            page: self.active_page,
                            x_pt: 0.0,
                            y_pt: 0.0,
                        },
                    ]
                } else {
                    Vec::new()
                }
            }
            "zoom_in" => self.handle_zoom(self.scale + ZOOM_STEP),
            "zoom_out" => self.handle_zoom(self.scale - ZOOM_STEP),
            "fit_width" => {
                let target_scale = self.compute_fit_width_scale();
                self.handle_zoom(target_scale)
            }
            "reload" => self.handle_reload(),
            "search" => self.handle_search(value.unwrap_or_default()),
            _ => Vec::new(),
        }
    }

    fn handle_search(&mut self, query: String) -> Vec<HostCommand> {
        let trimmed = query.trim().to_owned();
        let previous_pages: BTreeSet<u32> = self.search_matches.iter().map(|h| h.page).collect();

        self.search_query = trimmed.clone();
        self.search_matches.clear();

        let mut commands = Vec::new();
        if trimmed.is_empty() {
            for page in previous_pages {
                let text_boxes = self.text_boxes_cache.get(&page).cloned().unwrap_or_default();
                commands.push(HostCommand::SetOverlays {
                    page,
                    highlights: Vec::new(),
                    text_boxes,
                    links: Vec::new(),
                });
            }
            commands.push(self.build_chrome_command());
            return commands;
        }

        self.recompute_search_matches(&trimmed);

        let matched_pages: BTreeSet<u32> = self.search_matches.iter().map(|h| h.page).collect();
        let affected_pages: BTreeSet<u32> = previous_pages.union(&matched_pages).copied().collect();

        for page in affected_pages {
            let highlights = self.highlights_for_page(page);
            let text_boxes = self.text_boxes_cache.get(&page).cloned().unwrap_or_default();
            commands.push(HostCommand::SetOverlays {
                page,
                highlights,
                text_boxes,
                links: Vec::new(),
            });
        }

        if let Some(first_match) = self.search_matches.first() {
            self.active_page = first_match.page;
            commands.push(HostCommand::ScrollTo {
                page: first_match.page,
                x_pt: first_match.x_pt,
                y_pt: first_match.y_pt,
            });
        }

        commands.push(self.build_chrome_command());
        commands
    }

    fn handle_extension_message(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Vec<HostCommand> {
        if !self.extension_message_matches_current_path(&params) {
            return Vec::new();
        }
        match method {
            "pdf.scroll_to" => {
                let Some(raw_page) = params.get("page").and_then(|v| v.as_u64()) else {
                    return Vec::new();
                };
                let page = if self.pages.is_empty() {
                    raw_page.max(1) as u32
                } else {
                    (raw_page as u32).clamp(1, self.pages.len() as u32)
                };
                let x_pt = params
                    .get("x_pt")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0) as f32;
                let y_pt = params
                    .get("y_pt")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0) as f32;

                self.active_page = page;
                vec![
                    self.build_chrome_command(),
                    HostCommand::ScrollTo { page, x_pt, y_pt },
                ]
            }
            "pdf.highlight" => {
                let Some(page) = params
                    .get("page")
                    .and_then(|v| v.as_u64())
                    .map(|p| p as u32)
                else {
                    return Vec::new();
                };

                let mut highlights = Vec::new();
                if let Some(rects) = params.get("rects").and_then(|v| v.as_array()) {
                    for rect in rects {
                        let x_pt = rect
                            .get("x_pt")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0) as f32;
                        let y_pt = rect
                            .get("y_pt")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0) as f32;
                        let width_pt = rect
                            .get("width_pt")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0) as f32;
                        let height_pt = rect
                            .get("height_pt")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0) as f32;
                        highlights.push(HighlightRect {
                            page,
                            x_pt,
                            y_pt,
                            width_pt,
                            height_pt,
                            tone: UiTone::Accent,
                            opacity: EXTENSION_HIGHLIGHT_OPACITY,
                            pulse_ms: Some(EXTENSION_HIGHLIGHT_PULSE_MS),
                        });
                    }
                }

                let text_boxes = self.text_boxes_cache.get(&page).cloned().unwrap_or_default();
                vec![HostCommand::SetOverlays {
                    page,
                    highlights,
                    text_boxes,
                    links: Vec::new(),
                }]
            }
            "pdf.reload" => self.handle_reload(),
            _ => Vec::new(),
        }
    }

    fn extension_message_matches_current_path(&self, params: &serde_json::Value) -> bool {
        let Some(raw_path) = params.get("path").and_then(|v| v.as_str()) else {
            return true;
        };
        let Some(current) = self.current_path.as_deref() else {
            return false;
        };
        let Some(incoming) = path_from_file_uri(raw_path) else {
            return false;
        };
        paths_match(current, &incoming)
    }

    fn recompute_search_matches(&mut self, query: &str) {
        let Some(path) = self.current_path.clone() else {
            return;
        };

        let needle = query.to_lowercase();
        self.search_matches.clear();

        let page_numbers: Vec<u32> = self.pages.iter().map(|p| p.page).collect();
        for page in page_numbers {
            if !self.text_boxes_cache.contains_key(&page) {
                if let Ok(boxes) = self.backend.extract_text_boxes(&path, page) {
                    self.text_boxes_cache.insert(page, boxes);
                }
            }

            if let Some(boxes) = self.text_boxes_cache.get(&page) {
                for text_box in boxes {
                    if text_box.text.to_lowercase().contains(&needle) {
                        self.search_matches.push(HighlightRect {
                            page: text_box.page,
                            x_pt: text_box.x_pt,
                            y_pt: text_box.y_pt,
                            width_pt: text_box.width_pt,
                            height_pt: text_box.height_pt,
                            tone: UiTone::Warning,
                            opacity: SEARCH_HIGHLIGHT_OPACITY,
                            pulse_ms: None,
                        });
                    }
                }
            }
        }
    }

    fn highlights_for_page(&self, page: u32) -> Vec<HighlightRect> {
        self.search_matches
            .iter()
            .filter(|h| h.page == page)
            .cloned()
            .collect()
    }

    fn raster_dpi_for(&self, logical_dpi: f32) -> f32 {
        let hidpi_boost = (self.scale_factor / 2.0).max(1.0);
        (logical_dpi * hidpi_boost).clamp(MIN_RENDER_DPI, MAX_RENDER_DPI)
    }

    fn render_pages_and_overlays(
        &mut self,
        pages: &[u32],
        logical_dpi: f32,
        commands: &mut Vec<HostCommand>,
    ) {
        let Some(path) = self.current_path.clone() else {
            return;
        };
        if pages.is_empty() {
            return;
        }

        let render_dpi = self.raster_dpi_for(logical_dpi);
        let rendered_pages: Vec<(u32, Result<(u32, u32, Vec<u8>)>)> = if pages.len() == 1 {
            let page = pages[0];
            vec![(page, self.backend.render_page_rgba(&path, page, render_dpi))]
        } else {
            let backend = &self.backend;
            let path_ref = path.as_path();
            let next_idx = AtomicUsize::new(0);
            let worker_count = pages.len().min(MAX_PARALLEL_RENDERS);
            let mut indexed_results: Vec<(usize, u32, Result<(u32, u32, Vec<u8>)>)> =
                Vec::with_capacity(pages.len());

            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..worker_count)
                    .map(|_| {
                        let next_idx = &next_idx;
                        scope.spawn(move || {
                            let mut local = Vec::new();
                            loop {
                                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                                if idx >= pages.len() {
                                    break;
                                }
                                let page = pages[idx];
                                let rendered =
                                    backend.render_page_rgba(path_ref, page, render_dpi);
                                local.push((idx, page, rendered));
                            }
                            local
                        })
                    })
                    .collect();

                for handle in handles {
                    if let Ok(local) = handle.join() {
                        indexed_results.extend(local);
                    }
                }
            });

            indexed_results.sort_by_key(|(idx, _, _)| *idx);
            indexed_results
                .into_iter()
                .map(|(_, page, res)| (page, res))
                .collect()
        };

        let has_active_search = !self.search_query.is_empty();
        for (page, rendered) in rendered_pages {
            match rendered {
                Ok((width, height, rgba)) => match self.shm.write_tile(&rgba, width, height) {
                    Ok(tile) => {
                        commands.push(HostCommand::SetTile {
                            page,
                            dpi: logical_dpi,
                            tile,
                        });
                    }
                    Err(err) => {
                        log::error!("failed to write tile for page {page} to SHM: {err}");
                        commands.push(HostCommand::ShowStatus {
                            message: format!("Failed to buffer rendered page {page}: {err}"),
                            tone: UiTone::Error,
                        });
                    }
                },
                Err(err) => {
                    log::error!("failed to render page {page}: {err}");
                    commands.push(HostCommand::ShowStatus {
                        message: format!("Failed to render page {page}: {err}"),
                        tone: UiTone::Error,
                    });
                }
            }

            if has_active_search {
                if !self.text_boxes_cache.contains_key(&page) {
                    match self.backend.extract_text_boxes(&path, page) {
                        Ok(boxes) => {
                            self.text_boxes_cache.insert(page, boxes);
                        }
                        Err(err) => {
                            log::warn!("failed to extract text boxes for page {page}: {err}");
                        }
                    }
                }

                let text_boxes = self.text_boxes_cache.get(&page).cloned().unwrap_or_default();
                let highlights = self.highlights_for_page(page);
                commands.push(HostCommand::SetOverlays {
                    page,
                    highlights,
                    text_boxes,
                    links: Vec::new(),
                });
            }
        }
    }

    fn pages_to_rerender(&self) -> Vec<u32> {
        let total_pages = self.pages.len() as u32;
        if total_pages == 0 {
            return Vec::new();
        }
        if !self.visible_pages.is_empty() {
            return self
                .visible_pages
                .iter()
                .copied()
                .filter(|&p| p >= 1 && p <= total_pages)
                .collect();
        }
        let start = self.active_page.clamp(1, total_pages);
        let end = (start + INITIAL_PREFETCH_PAGES - 1).min(total_pages);
        (start..=end).collect()
    }

    fn compute_fit_width_scale(&self) -> f32 {
        let Some(viewport_width_px) = self.viewport_width_px else {
            return 1.0;
        };
        let Some(page_dims) = self
            .pages
            .iter()
            .find(|p| p.page == self.active_page)
            .or_else(|| self.pages.first())
        else {
            return 1.0;
        };
        if page_dims.width_pt <= 0.0 || viewport_width_px <= 0.0 {
            return 1.0;
        }
        // GPUI renders pages at `page_dims.width_pt * zoom` pixels directly.
        ((viewport_width_px - 32.0).max(100.0) / page_dims.width_pt).clamp(MIN_SCALE, MAX_SCALE)
    }

    fn build_chrome_command(&self) -> HostCommand {
        let total_pages = self.pages.len();
        let page_indicator = if total_pages == 0 {
            "0 / 0".to_owned()
        } else {
            format!("{} / {}", self.active_page, total_pages)
        };
        let zoom_percent = format!("{}%", (self.scale * 100.0).round() as u32);

        let toolbar = UiNode::Row {
            gap: 6.0,
            align: UiAlign::Center,
            children: vec![
                UiNode::Button {
                    id: "prev_page".to_owned(),
                    label: "Prev".to_owned(),
                    icon: Some("chevron_left".to_owned()),
                    tooltip: Some("Previous page".to_owned()),
                    disabled: self.active_page <= 1 || total_pages == 0,
                },
                UiNode::Badge {
                    text: page_indicator,
                    tone: UiTone::Default,
                },
                UiNode::Button {
                    id: "next_page".to_owned(),
                    label: "Next".to_owned(),
                    icon: Some("chevron_right".to_owned()),
                    tooltip: Some("Next page".to_owned()),
                    disabled: total_pages == 0 || self.active_page >= total_pages as u32,
                },
                UiNode::Divider,
                UiNode::Button {
                    id: "zoom_out".to_owned(),
                    label: "-".to_owned(),
                    icon: None,
                    tooltip: Some("Zoom out".to_owned()),
                    disabled: self.scale <= MIN_SCALE,
                },
                UiNode::Label {
                    text: zoom_percent,
                    tone: UiTone::Muted,
                },
                UiNode::Button {
                    id: "zoom_in".to_owned(),
                    label: "+".to_owned(),
                    icon: None,
                    tooltip: Some("Zoom in".to_owned()),
                    disabled: self.scale >= MAX_SCALE,
                },
                UiNode::Button {
                    id: "fit_width".to_owned(),
                    label: "Fit Width".to_owned(),
                    icon: None,
                    tooltip: Some("Fit page to viewport width".to_owned()),
                    disabled: total_pages == 0,
                },
                UiNode::Divider,
                UiNode::Button {
                    id: "reload".to_owned(),
                    label: "Reload".to_owned(),
                    icon: Some("arrow_circle".to_owned()),
                    tooltip: Some("Reload PDF".to_owned()),
                    disabled: self.current_path.is_none(),
                },
                UiNode::Spacer,
                UiNode::TextInput {
                    id: "search".to_owned(),
                    value: self.search_query.clone(),
                    placeholder: Some("Search PDF...".to_owned()),
                },
            ],
        };

        let status = if !self.search_query.is_empty() {
            let count = self.search_matches.len();
            if count == 1 {
                Some("1 match".to_owned())
            } else {
                Some(format!("{count} matches"))
            }
        } else if total_pages > 0 {
            Some(format!("Page {} of {total_pages}", self.active_page))
        } else {
            None
        };

        HostCommand::SetChrome {
            toolbar: Some(toolbar),
            sidebar: None,
            status,
        }
    }
}

/// Runs the newline-delimited JSON-RPC 2.0 event loop over `reader` and `writer`.
pub fn run_stdio_loop<B, R, W>(
    session: &mut PdfSidecarSession<B>,
    reader: R,
    mut writer: W,
) -> Result<()>
where
    B: PdfBackend,
    R: BufRead,
    W: Write,
{
    for line_result in reader.lines() {
        let line = line_result.context("failed to read JSON-RPC line from stdin")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let message: JsonRpcMessage = match serde_json::from_str(trimmed) {
            Ok(msg) => msg,
            Err(err) => {
                log::warn!("ignoring malformed JSON-RPC message: {err}");
                continue;
            }
        };

        match message {
            JsonRpcMessage::Notification(notif) => {
                if notif.method == VIEW_EVENT_METHOD {
                    match serde_json::from_value::<ViewEvent>(notif.params) {
                        Ok(event) => {
                            let commands = session.handle_event(event);
                            write_host_commands(&mut writer, &commands)?;
                        }
                        Err(err) => {
                            log::warn!("invalid `{VIEW_EVENT_METHOD}` params: {err}");
                        }
                    }
                }
            }
            JsonRpcMessage::Request(req) => {
                let response = match req.method.as_str() {
                    "ping" => JsonRpcResponse::ok(req.id, json!({ "pong": true })),
                    VIEW_EVENT_METHOD => match serde_json::from_value::<ViewEvent>(req.params) {
                        Ok(event) => {
                            let commands = session.handle_event(event);
                            write_host_commands(&mut writer, &commands)?;
                            JsonRpcResponse::ok(req.id, json!({ "ok": true }))
                        }
                        Err(err) => JsonRpcResponse::err(
                            req.id,
                            JsonRpcError::new(
                                error_codes::INVALID_PARAMS,
                                format!("invalid view/event params: {err}"),
                            ),
                        ),
                    },
                    other => JsonRpcResponse::err(
                        req.id,
                        JsonRpcError::new(
                            error_codes::METHOD_NOT_FOUND,
                            format!("unsupported method `{other}`"),
                        ),
                    ),
                };
                write_json_line(&mut writer, &response)?;
            }
            JsonRpcMessage::Response(_) => {}
        }
    }

    Ok(())
}

fn write_host_commands<W: Write>(writer: &mut W, commands: &[HostCommand]) -> Result<()> {
    for command in commands {
        let params = serde_json::to_value(command).context("failed to serialize HostCommand")?;
        let notification = JsonRpcNotification::new(HOST_COMMAND_METHOD, params);
        write_json_line(writer, &notification)?;
    }
    Ok(())
}

fn write_json_line<W: Write, T: serde::Serialize>(writer: &mut W, value: &T) -> Result<()> {
    let encoded = serde_json::to_string(value).context("failed to serialize JSON-RPC message")?;
    writeln!(writer, "{encoded}").context("failed to write JSON-RPC message to stdout")?;
    writer
        .flush()
        .context("failed to flush JSON-RPC message to stdout")?;
    Ok(())
}

fn path_from_file_uri(uri: &str) -> Option<PathBuf> {
    if let Some(rest) = uri.strip_prefix("file://") {
        let decoded = rest.replace("%20", " ");
        Some(PathBuf::from(decoded))
    } else if !uri.is_empty() && !uri.contains("://") {
        Some(PathBuf::from(uri))
    } else {
        None
    }
}

fn paths_match(current: &Path, incoming: &Path) -> bool {
    if current.as_os_str().is_empty() || incoming.as_os_str().is_empty() {
        return false;
    }
    if current == incoming {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (current.canonicalize(), incoming.canonicalize()) {
        if ca == cb {
            return true;
        }
    }
    current.ends_with(incoming) || incoming.ends_with(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use extension_sidecar::{Modifiers, MouseButton, TilePayload, read_shm_tile};
    use std::io::Cursor;
    use std::sync::Mutex;

    struct MockPdfBackend {
        pages: Mutex<Vec<PageDimensions>>,
        text_boxes: HashMap<u32, Vec<TextBox>>,
        render_calls: Mutex<Vec<(u32, f32)>>,
        extract_calls: Mutex<Vec<u32>>,
    }

    impl MockPdfBackend {
        fn new(page_count: u32) -> Self {
            let pages = (1..=page_count)
                .map(|page| PageDimensions {
                    page,
                    width_pt: 612.0,
                    height_pt: 792.0,
                })
                .collect();

            let mut text_boxes = HashMap::new();
            text_boxes.insert(
                1,
                vec![
                    TextBox {
                        page: 1,
                        x_pt: 72.0,
                        y_pt: 100.0,
                        width_pt: 80.0,
                        height_pt: 14.0,
                        text: "Introduction".to_owned(),
                    },
                    TextBox {
                        page: 1,
                        x_pt: 160.0,
                        y_pt: 100.0,
                        width_pt: 60.0,
                        height_pt: 14.0,
                        text: "Theorem".to_owned(),
                    },
                ],
            );
            text_boxes.insert(
                2,
                vec![TextBox {
                    page: 2,
                    x_pt: 90.0,
                    y_pt: 240.0,
                    width_pt: 70.0,
                    height_pt: 14.0,
                    text: "theorem".to_owned(),
                }],
            );

            Self {
                pages: Mutex::new(pages),
                text_boxes,
                render_calls: Mutex::new(Vec::new()),
                extract_calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl PdfBackend for MockPdfBackend {
        fn page_dimensions(&self, _path: &Path) -> Result<Vec<PageDimensions>> {
            Ok(self.pages.lock().unwrap().clone())
        }

        fn render_page_rgba(&self, _path: &Path, page: u32, dpi: f32) -> Result<(u32, u32, Vec<u8>)> {
            self.render_calls.lock().unwrap().push((page, dpi));
            // 2x2 RGBA tile encoding page number in the red channel.
            let r = (page & 0xff) as u8;
            let rgba = vec![
                r, 10, 20, 255, r, 30, 40, 255, r, 50, 60, 255, r, 70, 80, 255,
            ];
            Ok((2, 2, rgba))
        }

        fn extract_text_boxes(&self, _path: &Path, page: u32) -> Result<Vec<TextBox>> {
            self.extract_calls.lock().unwrap().push(page);
            Ok(self.text_boxes.get(&page).cloned().unwrap_or_default())
        }
    }

    fn make_session(page_count: u32) -> (PdfSidecarSession<MockPdfBackend>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let shm = ShmTileWriter::new_in(dir.path().to_path_buf()).unwrap();
        let session = PdfSidecarSession::with_shm_writer(MockPdfBackend::new(page_count), shm);
        (session, dir)
    }

    #[test]
    fn open_emits_title_pages_chrome_and_initial_tiles() {
        let (mut session, _dir) = make_session(5);

        let commands = session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetTitle { title } if title == "paper.pdf"
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetPages { pages, preserve_scroll }
                if pages.len() == 5 && !preserve_scroll
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetChrome { toolbar: Some(_), .. }
        )));

        let tiles: Vec<_> = commands
            .iter()
            .filter_map(|c| match c {
                HostCommand::SetTile { page, dpi, tile } => Some((*page, *dpi, tile)),
                _ => None,
            })
            .collect();
        assert_eq!(tiles.len(), 3);
        assert_eq!(tiles[0].0, 1);
        assert!((tiles[0].1 - BASE_DPI).abs() < 0.01);

        if let TilePayload::SharedMemory {
            path,
            offset,
            len,
            width,
            height,
        } = tiles[0].2
        {
            assert_eq!(*width, 2);
            assert_eq!(*height, 2);
            let pixels = read_shm_tile(path, *offset, *len).unwrap();
            assert_eq!(pixels[0], 1);
        } else {
            panic!("expected SharedMemory tile payload");
        }
    }

    #[test]
    fn reload_preserves_scroll_and_zoom() {
        let (mut session, _dir) = make_session(4);
        session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });
        session.handle_event(ViewEvent::UiAction {
            id: "zoom_in".to_owned(),
            value: None,
        });
        assert!((session.scale() - 1.25).abs() < 0.01);

        let commands = session.handle_event(ViewEvent::Reload);
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetPages { preserve_scroll: true, .. }
        )));
        let expected_dpi = BASE_DPI * 1.25;
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetTile { dpi, .. } if (*dpi - expected_dpi).abs() < 0.01
        )));
    }

    #[test]
    fn zoom_in_and_out_updates_scale_and_rerenders() {
        let (mut session, _dir) = make_session(2);
        session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        let zoom_in_cmds = session.handle_event(ViewEvent::UiAction {
            id: "zoom_in".to_owned(),
            value: None,
        });
        assert!((session.scale() - 1.25).abs() < 0.01);
        assert!(zoom_in_cmds.iter().any(|c| matches!(
            c,
            HostCommand::SetTile { dpi, .. } if (*dpi - BASE_DPI * 1.25).abs() < 0.01
        )));

        let zoom_out_cmds = session.handle_event(ViewEvent::UiAction {
            id: "zoom_out".to_owned(),
            value: None,
        });
        assert!((session.scale() - 1.0).abs() < 0.01);
        assert!(zoom_out_cmds.iter().any(|c| matches!(
            c,
            HostCommand::SetTile { dpi, .. } if (*dpi - BASE_DPI).abs() < 0.01
        )));

        // Fit width based on viewport resize: `(1200 - 32) / 612` directly without 96/72 scaling.
        session.handle_event(ViewEvent::Resize {
            width_px: 1200.0,
            height_px: 900.0,
            scale_factor: 2.0,
        });
        let fit_cmds = session.handle_event(ViewEvent::UiAction {
            id: "fit_width".to_owned(),
            value: None,
        });
        let expected_fit_scale = (1200.0 - 32.0) / 612.0;
        assert!((session.scale() - expected_fit_scale).abs() < 0.001);
        assert!(fit_cmds.iter().any(|c| matches!(c, HostCommand::SetTile { .. })));

        // Page navigation via prev_page / next_page.
        let next_cmds = session.handle_event(ViewEvent::UiAction {
            id: "next_page".to_owned(),
            value: None,
        });
        assert_eq!(session.active_page(), 2);
        assert!(next_cmds.iter().any(|c| matches!(
            c,
            HostCommand::ScrollTo { page: 2, .. }
        )));

        let prev_cmds = session.handle_event(ViewEvent::UiAction {
            id: "prev_page".to_owned(),
            value: None,
        });
        assert_eq!(session.active_page(), 1);
        assert!(prev_cmds.iter().any(|c| matches!(
            c,
            HostCommand::ScrollTo { page: 1, .. }
        )));
    }

    #[test]
    fn search_highlights_matching_text_boxes_and_scrolls_to_first_match() {
        let (mut session, _dir) = make_session(2);
        session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        let commands = session.handle_event(ViewEvent::Search {
            query: "THEOREM".to_owned(),
        });

        assert_eq!(session.search_matches().len(), 2);
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetOverlays { page: 1, highlights, .. } if highlights.len() == 1
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetOverlays { page: 2, highlights, .. } if highlights.len() == 1
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::ScrollTo { page: 1, x_pt, y_pt }
                if (*x_pt - 160.0).abs() < 0.01 && (*y_pt - 100.0).abs() < 0.01
        )));
    }

    #[test]
    fn ctrl_or_cmd_click_emits_pdf_clicked_extension_message() {
        let (mut session, _dir) = make_session(2);
        session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        // Plain click emits nothing.
        let plain = session.handle_event(ViewEvent::Click {
            page: 1,
            x_pt: 50.0,
            y_pt: 75.0,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
        });
        assert!(plain.is_empty());

        // Ctrl+click emits `pdf.clicked`.
        let ctrl_click = session.handle_event(ViewEvent::Click {
            page: 2,
            x_pt: 120.5,
            y_pt: 340.25,
            modifiers: Modifiers {
                control: true,
                ..Modifiers::default()
            },
            button: MouseButton::Left,
        });
        assert_eq!(ctrl_click.len(), 1);
        assert_eq!(
            ctrl_click[0],
            HostCommand::EmitExtensionMessage {
                target_extension: None,
                method: "pdf.clicked".to_owned(),
                params: json!({
                    "path": "/tmp/paper.pdf",
                    "page": 2,
                    "x_pt": 120.5,
                    "y_pt": 340.25,
                }),
            }
        );

        // Cmd+click also emits `pdf.clicked`.
        let cmd_click = session.handle_event(ViewEvent::Click {
            page: 1,
            x_pt: 10.0,
            y_pt: 20.0,
            modifiers: Modifiers {
                command: true,
                ..Modifiers::default()
            },
            button: MouseButton::Left,
        });
        assert_eq!(cmd_click.len(), 1);
        assert!(matches!(
            &cmd_click[0],
            HostCommand::EmitExtensionMessage { method, .. } if method == "pdf.clicked"
        ));
    }

    #[test]
    fn extension_messages_scroll_to_highlight_and_reload() {
        let (mut session, _dir) = make_session(4);
        session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        let scroll_cmds = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.scroll_to".to_owned(),
            params: json!({ "page": 3, "x_pt": 42.0, "y_pt": 180.0 }),
        });
        assert_eq!(session.active_page(), 3);
        assert!(scroll_cmds.iter().any(|c| matches!(
            c,
            HostCommand::ScrollTo { page: 3, x_pt, y_pt }
                if (*x_pt - 42.0).abs() < 0.01 && (*y_pt - 180.0).abs() < 0.01
        )));

        let highlight_cmds = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.highlight".to_owned(),
            params: json!({
                "page": 3,
                "rects": [{ "x_pt": 10.0, "y_pt": 20.0, "width_pt": 200.0, "height_pt": 14.0 }]
            }),
        });
        assert_eq!(highlight_cmds.len(), 1);
        match &highlight_cmds[0] {
            HostCommand::SetOverlays {
                page, highlights, ..
            } => {
                assert_eq!(*page, 3);
                assert_eq!(highlights.len(), 1);
                assert_eq!(highlights[0].tone, UiTone::Accent);
                assert_eq!(highlights[0].pulse_ms, Some(1500));
                assert!((highlights[0].width_pt - 200.0).abs() < 0.01);
            }
            other => panic!("expected SetOverlays, got {other:?}"),
        }

        let reload_cmds = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.reload".to_owned(),
            params: json!({}),
        });
        assert!(reload_cmds.iter().any(|c| matches!(
            c,
            HostCommand::SetPages { preserve_scroll: true, .. }
        )));

        // Messages targeting a different PDF path must be ignored.
        let ignored_scroll = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.scroll_to".to_owned(),
            params: json!({ "path": "/tmp/other.pdf", "page": 1, "x_pt": 0.0, "y_pt": 0.0 }),
        });
        assert!(ignored_scroll.is_empty());
        assert_eq!(session.active_page(), 3);

        let ignored_highlight = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.highlight".to_owned(),
            params: json!({
                "path": "/tmp/other.pdf",
                "page": 1,
                "rects": [{ "x_pt": 1.0, "y_pt": 2.0, "width_pt": 3.0, "height_pt": 4.0 }]
            }),
        });
        assert!(ignored_highlight.is_empty());

        let ignored_reload = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.reload".to_owned(),
            params: json!({ "path": "/tmp/other.pdf" }),
        });
        assert!(ignored_reload.is_empty());

        // Matching suffix path is accepted.
        let suffix_scroll = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.scroll_to".to_owned(),
            params: json!({ "path": "paper.pdf", "page": 2, "x_pt": 10.0, "y_pt": 20.0 }),
        });
        assert_eq!(session.active_page(), 2);
        assert!(suffix_scroll.iter().any(|c| matches!(
            c,
            HostCommand::ScrollTo { page: 2, .. }
        )));
    }

    #[test]
    fn stdio_loop_processes_view_events_and_emits_host_commands() {
        let (mut session, _dir) = make_session(2);
        let open_event = JsonRpcNotification::new(
            VIEW_EVENT_METHOD,
            serde_json::to_value(ViewEvent::Open {
                uri: "file:///tmp/demo.pdf".to_owned(),
                path: Some("/tmp/demo.pdf".to_owned()),
            })
            .unwrap(),
        );
        let input = format!("{}\n", serde_json::to_string(&open_event).unwrap());
        let mut output = Vec::new();

        run_stdio_loop(&mut session, Cursor::new(input), &mut output).unwrap();

        let output_str = String::from_utf8(output).unwrap();
        let emitted: Vec<HostCommand> = output_str
            .lines()
            .map(|line| {
                let notif: JsonRpcNotification = serde_json::from_str(line).unwrap();
                assert_eq!(notif.method, HOST_COMMAND_METHOD);
                serde_json::from_value(notif.params).unwrap()
            })
            .collect();

        assert!(emitted.iter().any(|c| matches!(
            c,
            HostCommand::SetTitle { title } if title == "demo.pdf"
        )));
        assert!(emitted.iter().any(|c| matches!(c, HostCommand::SetTile { .. })));
    }

    #[test]
    fn hidpi_scale_factor_boosts_raster_dpi_while_preserving_logical_tile_dpi() {
        let (mut session, _dir) = make_session(2);
        session.handle_event(ViewEvent::Resize {
            width_px: 1200.0,
            height_px: 900.0,
            scale_factor: 3.0,
        });

        let commands = session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        // Logical tile DPI must remain BASE_DPI (144.0) so host zoom layout stays accurate.
        let tile_dpis: Vec<f32> = commands
            .iter()
            .filter_map(|c| match c {
                HostCommand::SetTile { dpi, .. } => Some(*dpi),
                _ => None,
            })
            .collect();
        assert_eq!(tile_dpis.len(), 2);
        assert!(tile_dpis.iter().all(|&dpi| (dpi - BASE_DPI).abs() < 0.01));

        // Physical rasterization DPI passed to the backend is boosted to 144 * 1.5 = 216.0.
        let render_calls = session.backend.render_calls.lock().unwrap().clone();
        assert_eq!(render_calls.len(), 2);
        assert!(
            render_calls
                .iter()
                .all(|&(_, dpi)| (dpi - 216.0).abs() < 0.01)
        );

        // Zooming to 3.0x clamps physical rasterization DPI to 432.0 while reporting 432.0 logical DPI.
        session.backend.render_calls.lock().unwrap().clear();
        let zoom_cmds = session.handle_event(ViewEvent::Zoom { scale: 3.0 });
        assert!(zoom_cmds.iter().any(|c| matches!(
            c,
            HostCommand::SetTile { dpi, .. } if (*dpi - BASE_DPI * 3.0).abs() < 0.01
        )));
        let zoomed_calls = session.backend.render_calls.lock().unwrap().clone();
        assert!(
            zoomed_calls
                .iter()
                .all(|&(_, dpi)| (dpi - MAX_RENDER_DPI).abs() < 0.01)
        );
    }

    #[test]
    fn text_box_extraction_is_lazy_until_search() {
        let (mut session, _dir) = make_session(3);
        let open_cmds = session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        assert!(
            !open_cmds
                .iter()
                .any(|c| matches!(c, HostCommand::SetOverlays { .. }))
        );
        assert!(session.backend.extract_calls.lock().unwrap().is_empty());

        let search_cmds = session.handle_event(ViewEvent::Search {
            query: "theorem".to_owned(),
        });
        assert!(!session.backend.extract_calls.lock().unwrap().is_empty());
        assert!(
            search_cmds
                .iter()
                .any(|c| matches!(c, HostCommand::SetOverlays { .. }))
        );
    }

    #[test]
    fn parallel_request_tiles_preserves_page_order() {
        let (mut session, _dir) = make_session(6);
        session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        let commands = session.handle_event(ViewEvent::RequestTiles {
            pages: vec![1, 2, 3, 4, 5, 6],
            dpi: BASE_DPI,
        });

        let tile_pages: Vec<u32> = commands
            .iter()
            .filter_map(|c| match c {
                HostCommand::SetTile { page, tile, .. } => {
                    if let TilePayload::SharedMemory {
                        path, offset, len, ..
                    } = tile
                    {
                        let pixels = read_shm_tile(path, *offset, *len).unwrap();
                        assert_eq!(pixels[0], (*page & 0xff) as u8);
                    }
                    Some(*page)
                }
                _ => None,
            })
            .collect();
        assert_eq!(tile_pages, vec![1, 2, 3, 4, 5, 6]);
    }
}
