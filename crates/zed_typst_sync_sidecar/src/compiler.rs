//! Typst compilation backend and `tinymist` LSP request helpers.

use anyhow::{Context as _, Result, bail, ensure};
use extension_sidecar::HostCommand;
use serde_json::json;
use smol::io::{AsyncBufReadExt as _, BufReader};
use smol::process::{Child, Command, Stdio};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Default language server name for Typst (`tinymist`).
pub const TINYMIST_LANGUAGE_SERVER: &str = "tinymist";

/// Standard LSP method for executing server-side commands.
pub const WORKSPACE_EXECUTE_COMMAND: &str = "workspace/executeCommand";

/// A single rendered Typst page decoded into RGBA8 pixel bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedTypstPage {
    /// Zero-based page index.
    pub page: u32,
    /// Rasterized image width in pixels.
    pub width_px: u32,
    /// Rasterized image height in pixels.
    pub height_px: u32,
    /// Logical page width in typographic points (72 pt = 1 in).
    pub width_pt: f32,
    /// Logical page height in typographic points (72 pt = 1 in).
    pub height_pt: f32,
    /// Raw RGBA8 pixel buffer (`width_px * height_px * 4` bytes).
    pub rgba: Vec<u8>,
}

/// Abstract backend for compiling Typst documents to PNG pages or PDF files.
pub trait TypstBackend: Send + Sync {
    /// Compiles `typ_path` to PNG pages at `ppi` pixels-per-inch and decodes them to RGBA8.
    fn compile_to_png_pages(&self, typ_path: &Path, ppi: u32) -> Result<Vec<RenderedTypstPage>>;

    /// Compiles `typ_path` to a PDF document written to `output_pdf`.
    fn compile_to_pdf(&self, typ_path: &Path, output_pdf: &Path) -> Result<()>;

    /// Optionally returns the path to the `typst` CLI executable for spawning persistent
    /// `typst watch` background processes. Returns `None` for mock/in-memory backends.
    fn watch_binary(&self) -> Option<&Path> {
        None
    }
}

/// Event emitted by a persistent `typst watch` subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    /// `typst watch` finished compiling the document successfully.
    CompiledOk,
    /// `typst watch` reported a compilation error.
    CompiledErr(String),
}

/// Parses a single stderr line emitted by `typst watch` into a [`WatchEvent`].
pub fn parse_typst_watch_line(line: &str) -> Option<WatchEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("compiled successfully") {
        Some(WatchEvent::CompiledOk)
    } else if lower.contains("compiled with errors") || lower.contains("error:") {
        Some(WatchEvent::CompiledErr(trimmed.to_owned()))
    } else {
        None
    }
}

/// A persistent `typst watch <input.typ> <output.pdf>` subprocess that incrementally
/// recompiles a Typst document on save and streams [`WatchEvent`]s parsed from stderr.
pub struct TypstWatchProcess {
    typ_path: PathBuf,
    pdf_path: PathBuf,
    child: Option<Child>,
    alive: Arc<AtomicBool>,
}

impl TypstWatchProcess {
    /// Spawns `typst watch <typ_path> <pdf_path>` via `smol::process::Command` and starts
    /// a background reader thread that parses stderr lines into [`WatchEvent`]s.
    pub fn spawn<F>(
        typst_bin: &Path,
        typ_path: PathBuf,
        pdf_path: PathBuf,
        on_event: F,
    ) -> Result<Self>
    where
        F: Fn(WatchEvent) + Send + 'static,
    {
        let mut child = Command::new(typst_bin)
            .arg("watch")
            .arg(&typ_path)
            .arg(&pdf_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| {
                format!(
                    "failed to spawn '{}' watch for '{}'",
                    typst_bin.display(),
                    typ_path.display()
                )
            })?;

        let stderr = child
            .stderr
            .take()
            .context("typst watch child process missing piped stderr")?;

        let alive = Arc::new(AtomicBool::new(true));
        let alive_for_thread = Arc::clone(&alive);

        std::thread::Builder::new()
            .name("typst-watch-stderr".to_owned())
            .spawn(move || {
                smol::block_on(async move {
                    let mut reader = BufReader::new(stderr);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) => break,
                            Ok(_) => {
                                if let Some(event) = parse_typst_watch_line(&line) {
                                    on_event(event);
                                }
                            }
                            Err(err) => {
                                log::debug!("typst watch stderr reader stopped: {err}");
                                break;
                            }
                        }
                    }
                });
                alive_for_thread.store(false, Ordering::Release);
            })
            .context("failed to spawn typst watch stderr reader thread")?;

        Ok(Self {
            typ_path,
            pdf_path,
            child: Some(child),
            alive,
        })
    }

    /// Returns the watched `.typ` source path.
    pub fn typ_path(&self) -> &Path {
        &self.typ_path
    }

    /// Returns the target `.pdf` output path.
    pub fn pdf_path(&self) -> &Path {
        &self.pdf_path
    }

    /// Returns `true` while the watcher's stderr stream is still open.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
}

impl Drop for TypstWatchProcess {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = std::thread::Builder::new()
                .name("typst-watch-reaper".to_owned())
                .spawn(move || {
                    let _ = smol::block_on(child.status());
                });
        }
    }
}

/// Default [`TypstBackend`] invoking the `typst` CLI executable via `smol::process::Command`.
#[derive(Debug, Clone)]
pub struct CliTypstBackend {
    typst_bin: PathBuf,
}

impl Default for CliTypstBackend {
    fn default() -> Self {
        Self::new("typst")
    }
}

impl CliTypstBackend {
    /// Creates a new backend invoking the specified `typst` binary.
    pub fn new(typst_bin: impl Into<PathBuf>) -> Self {
        Self {
            typst_bin: typst_bin.into(),
        }
    }

    /// Returns the configured `typst` executable path.
    pub fn binary(&self) -> &Path {
        &self.typst_bin
    }
}

impl TypstBackend for CliTypstBackend {
    fn compile_to_png_pages(&self, typ_path: &Path, ppi: u32) -> Result<Vec<RenderedTypstPage>> {
        let ppi = ppi.max(1);
        let temp_dir =
            tempfile::tempdir().context("failed to create temporary directory for Typst PNGs")?;
        let output_pattern = temp_dir.path().join("page-{p}.png");

        let output = smol::block_on(async {
            Command::new(&self.typst_bin)
                .args(["compile", "--format", "png", "--ppi"])
                .arg(ppi.to_string())
                .arg(typ_path)
                .arg(&output_pattern)
                .output()
                .await
        })
        .with_context(|| {
            format!(
                "failed to execute '{}' to compile '{}'",
                self.typst_bin.display(),
                typ_path.display()
            )
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            bail!(
                "typst compile failed (exit {}): {}",
                output.status,
                if detail.is_empty() {
                    "unknown error"
                } else {
                    detail.as_str()
                }
            );
        }

        let mut page_files = collect_rendered_png_paths(temp_dir.path())?;
        page_files.sort_by_key(|(page_num, _)| *page_num);

        ensure!(
            !page_files.is_empty(),
            "typst compile succeeded for '{}' but produced no PNG pages",
            typ_path.display()
        );

        let mut pages = Vec::with_capacity(page_files.len());
        for (idx, (_, png_path)) in page_files.into_iter().enumerate() {
            let rgba_img = image::open(&png_path)
                .with_context(|| format!("failed to decode PNG '{}'", png_path.display()))?
                .to_rgba8();
            let (width_px, height_px) = rgba_img.dimensions();
            let width_pt = width_px as f32 * 72.0 / ppi as f32;
            let height_pt = height_px as f32 * 72.0 / ppi as f32;
            pages.push(RenderedTypstPage {
                page: idx as u32,
                width_px,
                height_px,
                width_pt,
                height_pt,
                rgba: rgba_img.into_raw(),
            });
        }

        Ok(pages)
    }

    fn compile_to_pdf(&self, typ_path: &Path, output_pdf: &Path) -> Result<()> {
        let file_name = output_pdf
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("output.pdf");
        let temp_pdf = output_pdf.with_file_name(format!(
            "{file_name}.tmp.{}.pdf",
            std::process::id()
        ));

        let output = smol::block_on(async {
            Command::new(&self.typst_bin)
                .arg("compile")
                .arg(typ_path)
                .arg(&temp_pdf)
                .output()
                .await
        })
        .map_err(|err| {
            let _ = std::fs::remove_file(&temp_pdf);
            err
        })
        .with_context(|| {
            format!(
                "failed to execute '{}' to export PDF for '{}'",
                self.typst_bin.display(),
                typ_path.display()
            )
        })?;

        if !output.status.success() {
            let _ = std::fs::remove_file(&temp_pdf);
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            bail!(
                "typst PDF export failed (exit {}): {}",
                output.status,
                if detail.is_empty() {
                    "unknown error"
                } else {
                    detail.as_str()
                }
            );
        }

        if let Err(err) = std::fs::rename(&temp_pdf, output_pdf) {
            let _ = std::fs::remove_file(&temp_pdf);
            return Err(err).with_context(|| {
                format!(
                    "failed to atomically rename '{}' to '{}'",
                    temp_pdf.display(),
                    output_pdf.display()
                )
            });
        }

        Ok(())
    }

    fn watch_binary(&self) -> Option<&Path> {
        Some(&self.typst_bin)
    }
}

/// Scans `dir` for `page-<number>.png` files emitted by `typst compile`.
pub fn collect_rendered_png_paths(dir: &Path) -> Result<Vec<(u32, PathBuf)>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("failed to read rendered PNG directory '{}'", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if let Some(page_num) = parse_page_png_number(&path) {
            entries.push((page_num, path));
        }
    }
    Ok(entries)
}

fn parse_page_png_number(path: &Path) -> Option<u32> {
    let file_name = path.file_name()?.to_str()?;
    let rest = file_name.strip_prefix("page-")?.strip_suffix(".png")?;
    rest.parse::<u32>().ok()
}

/// Builds a `HostCommand::SendLspRequest` instructing `tinymist` to scroll the preview
/// to the given source position (`tinymist.scrollPreview`).
pub fn tinymist_scroll_preview_request(typ_path: &Path, line: u32, column: u32) -> HostCommand {
    HostCommand::SendLspRequest {
        language_server: TINYMIST_LANGUAGE_SERVER.to_owned(),
        method: WORKSPACE_EXECUTE_COMMAND.to_owned(),
        params: json!({
            "command": "tinymist.scrollPreview",
            "arguments": [
                {
                    "event": "panelScrollTo",
                    "filepath": typ_path.to_string_lossy(),
                    "line": line,
                    "character": column,
                }
            ],
        }),
    }
}

/// Builds a `HostCommand::SendLspRequest` instructing `tinymist` to export the Typst
/// document to PDF (`tinymist.exportPdf`).
pub fn tinymist_export_pdf_request(typ_path: &Path, output_pdf: Option<&Path>) -> HostCommand {
    let arguments = match output_pdf {
        Some(pdf) => json!([
            typ_path.to_string_lossy(),
            { "outputPath": pdf.to_string_lossy() }
        ]),
        None => json!([typ_path.to_string_lossy()]),
    };

    HostCommand::SendLspRequest {
        language_server: TINYMIST_LANGUAGE_SERVER.to_owned(),
        method: WORKSPACE_EXECUTE_COMMAND.to_owned(),
        params: json!({
            "command": "tinymist.exportPdf",
            "arguments": arguments,
        }),
    }
}

/// Builds a `HostCommand::SendLspRequest` instructing `tinymist` to inspect/reverse-sync
/// a preview coordinate (`tinymist.doInspectPreview`).
pub fn tinymist_inspect_preview_request(
    typ_path: &Path,
    page: u32,
    x_pt: f32,
    y_pt: f32,
) -> HostCommand {
    HostCommand::SendLspRequest {
        language_server: TINYMIST_LANGUAGE_SERVER.to_owned(),
        method: WORKSPACE_EXECUTE_COMMAND.to_owned(),
        params: json!({
            "command": "tinymist.doInspectPreview",
            "arguments": [
                {
                    "filepath": typ_path.to_string_lossy(),
                    "page": page,
                    "x": x_pt,
                    "y": y_pt,
                }
            ],
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_typst_watch_line_recognizes_success() {
        assert_eq!(
            parse_typst_watch_line("[15:01:20] compiled successfully in 23.45 ms\n"),
            Some(WatchEvent::CompiledOk)
        );
        assert_eq!(
            parse_typst_watch_line("compiled successfully"),
            Some(WatchEvent::CompiledOk)
        );
    }

    #[test]
    fn parse_typst_watch_line_recognizes_errors() {
        assert_eq!(
            parse_typst_watch_line("[15:01:25] compiled with errors\n"),
            Some(WatchEvent::CompiledErr(
                "[15:01:25] compiled with errors".to_owned()
            ))
        );
        assert_eq!(
            parse_typst_watch_line("error: unclosed delimiter\n"),
            Some(WatchEvent::CompiledErr(
                "error: unclosed delimiter".to_owned()
            ))
        );
        assert_eq!(
            parse_typst_watch_line("  Error: unknown variable: foo  "),
            Some(WatchEvent::CompiledErr(
                "Error: unknown variable: foo".to_owned()
            ))
        );
    }

    #[test]
    fn parse_typst_watch_line_ignores_unrelated_output() {
        assert_eq!(parse_typst_watch_line(""), None);
        assert_eq!(parse_typst_watch_line("   \n"), None);
        assert_eq!(parse_typst_watch_line("watching paper.typ"), None);
        assert_eq!(parse_typst_watch_line("writing to paper.pdf"), None);
        assert_eq!(parse_typst_watch_line("  ┌─ paper.typ:4:1"), None);
        assert_eq!(parse_typst_watch_line("warning: unused variable"), None);
    }
}
