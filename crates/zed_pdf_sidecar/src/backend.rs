//! Pluggable PDF rendering and text-extraction backends.
//!
//! The [`PdfBackend`] trait isolates all PDF-engine-specific logic from the
//! JSON-RPC sidecar session so that [`PopplerBackend`] can later be swapped
//! for an in-process engine such as `pdfium` or `hayro` without changing any
//! protocol handling.

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use extension_sidecar::{PageDimensions, TextBox};
use smol::process::{Command, Stdio};
use std::path::Path;

/// Default US Letter page dimensions in typographic points (8.5" x 11" at 72 pt/in).
const DEFAULT_PAGE_WIDTH_PT: f32 = 612.0;
const DEFAULT_PAGE_HEIGHT_PT: f32 = 792.0;

/// Abstraction over a PDF rendering and text-extraction engine.
///
/// All page numbers are **1-indexed** (`1..=page_count`), and all page
/// coordinates are expressed in typographic points (`72 pt = 1 in`).
pub trait PdfBackend: Send + Sync {
    /// Returns the dimensions (in typographic points) for every page of the
    /// PDF document at `path`, ordered by 1-indexed page number.
    fn page_dimensions(&self, path: &Path) -> Result<Vec<PageDimensions>>;

    /// Renders 1-indexed `page` of the PDF at `path` at the requested `dpi`.
    ///
    /// Returns `(width_px, height_px, rgba8_pixels)`.
    fn render_page_rgba(&self, path: &Path, page: u32, dpi: f32) -> Result<(u32, u32, Vec<u8>)>;

    /// Extracts word-level [`TextBox`] overlays (in page-point coordinates)
    /// for 1-indexed `page` of the PDF at `path`.
    fn extract_text_boxes(&self, path: &Path, page: u32) -> Result<Vec<TextBox>>;
}

/// [`PdfBackend`] implementation backed by the Poppler CLI suite
/// (`pdfinfo`, `pdftoppm`, and `pdftotext`).
#[derive(Debug, Clone)]
pub struct PopplerBackend {
    pdfinfo_bin: String,
    pdftoppm_bin: String,
    pdftotext_bin: String,
}

impl Default for PopplerBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl PopplerBackend {
    /// Creates a new [`PopplerBackend`] using `pdfinfo`, `pdftoppm`, and
    /// `pdftotext` from `PATH`.
    pub fn new() -> Self {
        Self {
            pdfinfo_bin: "pdfinfo".to_owned(),
            pdftoppm_bin: "pdftoppm".to_owned(),
            pdftotext_bin: "pdftotext".to_owned(),
        }
    }

    /// Overrides the executable paths for the Poppler tools.
    pub fn with_binaries(
        pdfinfo_bin: impl Into<String>,
        pdftoppm_bin: impl Into<String>,
        pdftotext_bin: impl Into<String>,
    ) -> Self {
        Self {
            pdfinfo_bin: pdfinfo_bin.into(),
            pdftoppm_bin: pdftoppm_bin.into(),
            pdftotext_bin: pdftotext_bin.into(),
        }
    }

    fn run_command(&self, program: &str, args: &[String]) -> Result<Vec<u8>> {
        let output = smol::block_on(async {
            Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .await
        })
        .with_context(|| format!("failed to execute `{program}`"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "`{program}` exited with {}: {}",
                output.status,
                stderr.trim()
            );
        }

        Ok(output.stdout)
    }
}

impl PdfBackend for PopplerBackend {
    fn page_dimensions(&self, path: &Path) -> Result<Vec<PageDimensions>> {
        let path_str = path.to_string_lossy().into_owned();
        let summary_bytes = self.run_command(&self.pdfinfo_bin, std::slice::from_ref(&path_str))?;
        let summary = String::from_utf8_lossy(&summary_bytes);
        let summary_pages = parse_pdfinfo_output(&summary)?;

        if summary_pages.len() <= 1 {
            return Ok(summary_pages);
        }

        // Query per-page dimensions for multi-page documents (e.g. mixed portrait/landscape).
        let args = vec![
            "-f".to_owned(),
            "1".to_owned(),
            "-l".to_owned(),
            summary_pages.len().to_string(),
            path_str,
        ];
        match self.run_command(&self.pdfinfo_bin, &args) {
            Ok(detailed_bytes) => {
                let detailed = String::from_utf8_lossy(&detailed_bytes);
                match parse_pdfinfo_output(&detailed) {
                    Ok(pages) if pages.len() == summary_pages.len() => Ok(pages),
                    _ => Ok(summary_pages),
                }
            }
            Err(_) => Ok(summary_pages),
        }
    }

    fn render_page_rgba(&self, path: &Path, page: u32, dpi: f32) -> Result<(u32, u32, Vec<u8>)> {
        ensure!(page >= 1, "PDF page numbers are 1-indexed, got {page}");
        let dpi_clamped = dpi.clamp(18.0, 600.0);
        let page_str = page.to_string();
        let dpi_str = format!("{dpi_clamped:.2}");
        let path_str = path.to_string_lossy().into_owned();

        let args = vec![
            "-png".to_owned(),
            "-r".to_owned(),
            dpi_str,
            "-f".to_owned(),
            page_str.clone(),
            "-l".to_owned(),
            page_str,
            "-singlefile".to_owned(),
            path_str,
        ];

        let png_bytes = self
            .run_command(&self.pdftoppm_bin, &args)
            .with_context(|| format!("failed to render page {page} with pdftoppm"))?;

        let decoded = image::load_from_memory(&png_bytes)
            .with_context(|| format!("failed to decode PNG output for page {page}"))?
            .to_rgba8();

        let width = decoded.width();
        let height = decoded.height();
        Ok((width, height, decoded.into_raw()))
    }

    fn extract_text_boxes(&self, path: &Path, page: u32) -> Result<Vec<TextBox>> {
        ensure!(page >= 1, "PDF page numbers are 1-indexed, got {page}");
        let page_str = page.to_string();
        let path_str = path.to_string_lossy().into_owned();

        let args = vec![
            "-f".to_owned(),
            page_str.clone(),
            "-l".to_owned(),
            page_str,
            "-bbox-layout".to_owned(),
            path_str,
            "-".to_owned(),
        ];

        let xhtml_bytes = self
            .run_command(&self.pdftotext_bin, &args)
            .with_context(|| format!("failed to extract text boxes for page {page}"))?;
        let xhtml = String::from_utf8_lossy(&xhtml_bytes);
        Ok(parse_pdftotext_bbox(&xhtml, page))
    }
}

/// Parses the stdout of `pdfinfo` (either single-summary or `-f 1 -l N`
/// per-page output) into a 1-indexed list of [`PageDimensions`].
pub fn parse_pdfinfo_output(stdout: &str) -> Result<Vec<PageDimensions>> {
    let mut page_count: Option<u32> = None;
    let mut default_size: Option<(f32, f32)> = None;
    let mut per_page_sizes: Vec<PageDimensions> = Vec::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Pages:") {
            if let Ok(count) = rest.trim().parse::<u32>() {
                page_count = Some(count);
            }
        } else if let Some(rest) = trimmed.strip_prefix("Page size:") {
            if let Some(dims) = parse_size_pts(rest) {
                default_size = Some(dims);
            }
        } else if let Some(rest) = trimmed.strip_prefix("Page ") {
            // Format: `Page    1 size: 612 x 792 pts (letter)`
            if let Some((page_num_str, size_part)) = rest.split_once("size:") {
                if let (Ok(page_num), Some((width_pt, height_pt))) = (
                    page_num_str.trim().parse::<u32>(),
                    parse_size_pts(size_part),
                ) {
                    if page_num >= 1 {
                        per_page_sizes.push(PageDimensions {
                            page: page_num,
                            width_pt,
                            height_pt,
                        });
                    }
                }
            }
        }
    }

    if !per_page_sizes.is_empty() {
        per_page_sizes.sort_by_key(|p| p.page);
        return Ok(per_page_sizes);
    }

    let count = page_count.ok_or_else(|| anyhow!("pdfinfo output did not contain a `Pages:` field"))?;
    let (width_pt, height_pt) = default_size.unwrap_or((DEFAULT_PAGE_WIDTH_PT, DEFAULT_PAGE_HEIGHT_PT));

    Ok((1..=count)
        .map(|page| PageDimensions {
            page,
            width_pt,
            height_pt,
        })
        .collect())
}

fn parse_size_pts(input: &str) -> Option<(f32, f32)> {
    let (width_part, rest) = input.split_once('x')?;
    let width_pt = width_part.trim().parse::<f32>().ok()?;
    let height_token = rest.split_whitespace().next()?;
    let height_pt = height_token.parse::<f32>().ok()?;
    if width_pt.is_finite() && height_pt.is_finite() && width_pt > 0.0 && height_pt > 0.0 {
        Some((width_pt, height_pt))
    } else {
        None
    }
}

/// Parses `<word xMin="..." yMin="..." xMax="..." yMax="...">text</word>`
/// elements produced by `pdftotext -bbox-layout` into [`TextBox`] overlays.
pub fn parse_pdftotext_bbox(xhtml: &str, page: u32) -> Vec<TextBox> {
    let mut boxes = Vec::new();
    let mut remaining = xhtml;

    while let Some(word_start) = remaining.find("<word") {
        let after_tag = &remaining[word_start + "<word".len()..];
        // Ensure `<word` is followed by whitespace or `>` (not e.g. `<wordwrap`).
        let Some(first_char) = after_tag.chars().next() else {
            break;
        };
        if !first_char.is_whitespace() && first_char != '>' {
            remaining = after_tag;
            continue;
        }

        let Some(open_end) = after_tag.find('>') else {
            break;
        };
        let attrs = &after_tag[..open_end];
        let body_and_rest = &after_tag[open_end + 1..];
        let Some(close_idx) = body_and_rest.find("</word>") else {
            break;
        };
        let raw_text = &body_and_rest[..close_idx];
        remaining = &body_and_rest[close_idx + "</word>".len()..];

        let Some(x_min) = parse_xml_attr_f32(attrs, "xMin") else {
            continue;
        };
        let Some(y_min) = parse_xml_attr_f32(attrs, "yMin") else {
            continue;
        };
        let Some(x_max) = parse_xml_attr_f32(attrs, "xMax") else {
            continue;
        };
        let Some(y_max) = parse_xml_attr_f32(attrs, "yMax") else {
            continue;
        };

        let text = decode_xml_entities(raw_text);
        if text.is_empty() {
            continue;
        }

        boxes.push(TextBox {
            page,
            x_pt: x_min,
            y_pt: y_min,
            width_pt: (x_max - x_min).max(0.0),
            height_pt: (y_max - y_min).max(0.0),
            text,
        });
    }

    boxes
}

fn parse_xml_attr_f32(attrs: &str, name: &str) -> Option<f32> {
    let mut search = attrs;
    while let Some(idx) = search.find(name) {
        let after_name = &search[idx + name.len()..];
        let after_ws = after_name.trim_start();
        if let Some(after_eq) = after_ws.strip_prefix('=') {
            let after_eq_ws = after_eq.trim_start();
            let quote = after_eq_ws.chars().next()?;
            if quote == '"' || quote == '\'' {
                let value_rest = &after_eq_ws[1..];
                let end_quote = value_rest.find(quote)?;
                return value_rest[..end_quote].trim().parse::<f32>().ok();
            }
        }
        search = after_name;
    }
    None
}

fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }

    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';') {
            let entity = &after_amp[..semi];
            let decoded_char = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded_char {
                out.push(ch);
            } else {
                out.push('&');
                out.push_str(entity);
                out.push(';');
            }
            rest = &after_amp[semi + 1..];
        } else {
            out.push('&');
            rest = after_amp;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_pdfinfo_uniform_pages() {
        let stdout = "\
Title:          Attention Is All You Need
Pages:          3
Page size:      612 x 792 pts (letter)
Page rot:       0
File size:      2215244 bytes
";
        let pages = parse_pdfinfo_output(stdout).unwrap();
        assert_eq!(
            pages,
            vec![
                PageDimensions {
                    page: 1,
                    width_pt: 612.0,
                    height_pt: 792.0,
                },
                PageDimensions {
                    page: 2,
                    width_pt: 612.0,
                    height_pt: 792.0,
                },
                PageDimensions {
                    page: 3,
                    width_pt: 612.0,
                    height_pt: 792.0,
                },
            ]
        );
    }

    #[test]
    fn parse_pdfinfo_per_page_mixed_dimensions() {
        let stdout = "\
Pages:          2
Page    1 size: 595.28 x 841.89 pts (A4)
Page    1 rot:  0
Page    2 size: 841.89 x 595.28 pts (A4)
Page    2 rot:  0
";
        let pages = parse_pdfinfo_output(stdout).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].page, 1);
        assert!((pages[0].width_pt - 595.28).abs() < 0.01);
        assert!((pages[0].height_pt - 841.89).abs() < 0.01);
        assert_eq!(pages[1].page, 2);
        assert!((pages[1].width_pt - 841.89).abs() < 0.01);
        assert!((pages[1].height_pt - 595.28).abs() < 0.01);
    }

    #[test]
    fn parse_pdfinfo_missing_pages_errors() {
        let err = parse_pdfinfo_output("Title: Empty\n").unwrap_err();
        assert!(err.to_string().contains("Pages:"));
    }

    #[test]
    fn parse_pdftotext_bbox_extracts_words_and_unescapes_entities() {
        let xhtml = r#"<!DOCTYPE html PUBLIC "-//W3C//DTD XHTML 1.0 Transitional//EN">
<html xmlns="http://www.w3.org/1999/xhtml">
<body>
<doc>
  <page width="612.000000" height="792.000000">
    <flow>
      <block xMin="72.00" yMin="72.00" xMax="250.00" yMax="90.00">
        <line xMin="72.00" yMin="72.00" xMax="250.00" yMax="90.00">
          <word xMin="72.00" yMin="72.50" xMax="120.25" yMax="84.50">Theorem</word>
          <word xMin="125.00" yMin="72.50" xMax="180.00" yMax="84.50">A&amp;B&lt;1&gt;</word>
          <word xMin="185.00" yMin="72.50" xMax="220.00" yMax="84.50">&#x3B1;=&quot;x&quot;</word>
        </line>
      </block>
    </flow>
  </page>
</doc>
</body>
</html>"#;

        let boxes = parse_pdftotext_bbox(xhtml, 2);
        assert_eq!(boxes.len(), 3);

        assert_eq!(boxes[0].page, 2);
        assert_eq!(boxes[0].text, "Theorem");
        assert!((boxes[0].x_pt - 72.0).abs() < 0.01);
        assert!((boxes[0].y_pt - 72.5).abs() < 0.01);
        assert!((boxes[0].width_pt - 48.25).abs() < 0.01);
        assert!((boxes[0].height_pt - 12.0).abs() < 0.01);

        assert_eq!(boxes[1].text, "A&B<1>");
        assert_eq!(boxes[2].text, "α=\"x\"");
    }
}
