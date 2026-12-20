//! SyncTeX CLI runner, output parsers, and `.tex` -> `.pdf` resolution helpers.

use anyhow::{Context as _, Result, anyhow};
use serde::{Deserialize, Serialize};
use smol::process::Command;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// A single PDF location produced by SyncTeX forward search (`synctex view`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncTexForwardHit {
    /// 1-based PDF page number reported by SyncTeX.
    pub page: u32,
    /// Horizontal offset from the left edge of the page in PDF points.
    pub h: f32,
    /// Vertical baseline offset from the top edge of the page in PDF points.
    pub v: f32,
    /// Bounding box width in PDF points.
    pub width: f32,
    /// Bounding box height in PDF points.
    pub height: f32,
}

/// A `.tex` source location produced by SyncTeX inverse search (`synctex edit`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncTexInverseHit {
    /// Resolved path to the `.tex` source file.
    pub path: PathBuf,
    /// 1-based line number in the `.tex` source file.
    pub line: u32,
    /// 0-based column offset in the `.tex` source file.
    pub column: u32,
}

/// Abstraction over SyncTeX forward and inverse search execution.
pub trait SyncTexRunner: Send + Sync {
    /// Maps a `.tex` source position (`line`, `column`) to one or more boxes in `pdf_path`.
    fn forward_search(
        &self,
        tex_path: &Path,
        line: u32,
        column: u32,
        pdf_path: &Path,
    ) -> Result<Vec<SyncTexForwardHit>>;

    /// Maps a PDF click (`page`, `x_pt`, `y_pt`) back to its `.tex` source location.
    fn inverse_search(
        &self,
        pdf_path: &Path,
        page: u32,
        x_pt: f32,
        y_pt: f32,
    ) -> Result<Option<SyncTexInverseHit>>;
}

/// Returns `true` if `err` was caused by the `synctex` executable not being found on `PATH`.
pub fn is_synctex_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|io_err| io_err.kind() == io::ErrorKind::NotFound)
    })
}

/// [`SyncTexRunner`] backed by the `synctex` command-line utility.
#[derive(Debug, Clone)]
pub struct CliSyncTexRunner {
    binary: PathBuf,
}

impl Default for CliSyncTexRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl CliSyncTexRunner {
    /// Creates a runner invoking `synctex` from `PATH`.
    pub fn new() -> Self {
        Self {
            binary: PathBuf::from("synctex"),
        }
    }

    /// Creates a runner invoking a specific `synctex` executable path.
    pub fn with_binary(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
        }
    }
}

impl SyncTexRunner for CliSyncTexRunner {
    fn forward_search(
        &self,
        tex_path: &Path,
        line: u32,
        column: u32,
        pdf_path: &Path,
    ) -> Result<Vec<SyncTexForwardHit>> {
        let input_spec = format!("{}:{}:{}", line.max(1), column, tex_path.display());
        let output = smol::block_on(
            Command::new(&self.binary)
                .arg("view")
                .arg("-i")
                .arg(&input_spec)
                .arg("-o")
                .arg(pdf_path)
                .output(),
        )
        .with_context(|| format!("failed to execute `{}` for forward search", self.binary.display()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!(
                "synctex view exited with {}: {}",
                output.status,
                stderr.trim()
            ));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(parse_forward_output(&stdout))
    }

    fn inverse_search(
        &self,
        pdf_path: &Path,
        page: u32,
        x_pt: f32,
        y_pt: f32,
    ) -> Result<Option<SyncTexInverseHit>> {
        let output_spec = format!("{}:{}:{}:{}", page.max(1), x_pt, y_pt, pdf_path.display());
        let output = smol::block_on(
            Command::new(&self.binary)
                .arg("edit")
                .arg("-o")
                .arg(&output_spec)
                .output(),
        )
        .with_context(|| format!("failed to execute `{}` for inverse search", self.binary.display()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!(
                "synctex edit exited with {}: {}",
                output.status,
                stderr.trim()
            ));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(parse_inverse_output(&stdout))
    }
}

/// Parses the stdout of `synctex view` into a list of [`SyncTexForwardHit`]s.
pub fn parse_forward_output(stdout: &str) -> Vec<SyncTexForwardHit> {
    #[derive(Default)]
    struct PendingHit {
        page: Option<u32>,
        h: Option<f32>,
        v: Option<f32>,
        x: Option<f32>,
        y: Option<f32>,
        width: Option<f32>,
        height: Option<f32>,
    }

    impl PendingHit {
        fn into_hit(self) -> Option<SyncTexForwardHit> {
            let page = self.page?;
            let h = self.h.or(self.x)?;
            let v = self.v.or(self.y)?;
            Some(SyncTexForwardHit {
                page,
                h,
                v,
                width: self.width.unwrap_or(0.0),
                height: self.height.unwrap_or(0.0),
            })
        }
    }

    let mut hits = Vec::new();
    let mut current = PendingHit::default();

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "SyncTeX result end" {
            if let Some(hit) = std::mem::take(&mut current).into_hit() {
                hits.push(hit);
            }
            continue;
        }

        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();

        match key {
            "Page" => {
                if let Some(hit) = std::mem::take(&mut current).into_hit() {
                    hits.push(hit);
                }
                current.page = value.parse::<u32>().ok();
            }
            "h" => {
                current.h = value.parse::<f32>().ok();
            }
            "v" => {
                current.v = value.parse::<f32>().ok();
            }
            "x" => {
                current.x = value.parse::<f32>().ok();
            }
            "y" => {
                current.y = value.parse::<f32>().ok();
            }
            "W" => {
                current.width = value.parse::<f32>().ok();
            }
            "H" => {
                current.height = value.parse::<f32>().ok();
            }
            _ => {}
        }
    }

    if let Some(hit) = current.into_hit() {
        hits.push(hit);
    }

    hits
}

/// Parses the stdout of `synctex edit` into a [`SyncTexInverseHit`], if present.
pub fn parse_inverse_output(stdout: &str) -> Option<SyncTexInverseHit> {
    let mut input: Option<PathBuf> = None;
    let mut line_num: Option<u32> = None;
    let mut column: u32 = 0;

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "SyncTeX result end" && input.is_some() && line_num.is_some() {
            break;
        }

        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();

        match key {
            "Input" if !value.is_empty() => {
                input = Some(normalize_synctex_path(Path::new(value)));
            }
            "Line" => {
                if let Ok(parsed) = value.parse::<i32>() {
                    line_num = Some(parsed.max(1) as u32);
                }
            }
            "Column" => {
                if let Ok(parsed) = value.parse::<i32>() {
                    column = parsed.max(0) as u32;
                }
            }
            _ => {}
        }
    }

    Some(SyncTexInverseHit {
        path: input?,
        line: line_num?,
        column,
    })
}

/// Cleans redundant `.` components that TeX commonly embeds in SyncTeX `Input:` paths
/// (for example `/path/to/./sections/intro.tex` -> `/path/to/sections/intro.tex`).
fn normalize_synctex_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        if component != Component::CurDir {
            normalized.push(component.as_os_str());
        }
    }
    if normalized.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        normalized
    }
}

/// Parses a `% !TEX root = <path>` magic comment from the leading lines of a `.tex` file.
pub fn parse_tex_root_directive(content: &str) -> Option<PathBuf> {
    for raw_line in content.lines().take(25) {
        let trimmed = raw_line.trim();
        let Some(comment) = trimmed.strip_prefix('%') else {
            continue;
        };
        let comment = comment.trim_start();
        let Some(after_bang) = comment.strip_prefix('!') else {
            continue;
        };
        let Some((lhs, rhs)) = after_bang.split_once('=') else {
            continue;
        };
        let tokens: Vec<&str> = lhs.split_whitespace().collect();
        if tokens.len() == 2
            && tokens[0].eq_ignore_ascii_case("tex")
            && tokens[1].eq_ignore_ascii_case("root")
        {
            let root_str = rhs.trim().trim_matches('"').trim_matches('\'');
            if !root_str.is_empty() {
                return Some(PathBuf::from(root_str));
            }
        }
    }
    None
}

/// Resolves the compiled `.pdf` path corresponding to `tex_path`.
///
/// Checks `% !TEX root = ...` first (if present in `tex_path`), and for the target
/// `.tex` file probes `<stem>.pdf` in the same directory, `build/<stem>.pdf`, and
/// `out/<stem>.pdf`.
pub fn resolve_pdf_for_tex(tex_path: &Path) -> Option<PathBuf> {
    if let Ok(content) = fs::read_to_string(tex_path) {
        if let Some(root_rel) = parse_tex_root_directive(&content) {
            let root_path = if root_rel.is_absolute() {
                root_rel
            } else if let Some(parent) = tex_path.parent() {
                normalize_synctex_path(&parent.join(root_rel))
            } else {
                root_rel
            };
            if let Some(pdf) = probe_pdf_candidates(&root_path) {
                return Some(pdf);
            }
        }
    }

    probe_pdf_candidates(tex_path)
}

fn probe_pdf_candidates(tex_path: &Path) -> Option<PathBuf> {
    let stem = tex_path.file_stem()?.to_str()?;
    let pdf_name = format!("{stem}.pdf");
    let parent = tex_path.parent().unwrap_or_else(|| Path::new(""));

    let candidates = [
        parent.join(&pdf_name),
        parent.join("build").join(&pdf_name),
        parent.join("out").join(&pdf_name),
    ];

    candidates.into_iter().find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parse_forward_output_multiple_hits() {
        let stdout = "\
This is SyncTeX command line utility, version 1.5
SyncTeX result begin
Output:/tmp/paper.pdf
Page:2
x:133.768326
y:412.501221
h:72.000000
v:420.125000
W:468.000000
H:11.955170
before:
offset:0
middle:
after:
Page:2
x:133.768326
y:424.501221
h:72.000000
v:432.500000
W:310.500000
H:12.000000
SyncTeX result end
";

        let hits = parse_forward_output(stdout);
        assert_eq!(
            hits,
            vec![
                SyncTexForwardHit {
                    page: 2,
                    h: 72.0,
                    v: 420.125,
                    width: 468.0,
                    height: 11.95517,
                },
                SyncTexForwardHit {
                    page: 2,
                    h: 72.0,
                    v: 432.5,
                    width: 310.5,
                    height: 12.0,
                },
            ]
        );
    }

    #[test]
    fn parse_forward_output_empty_result() {
        let stdout = "\
This is SyncTeX command line utility, version 1.5
SyncTeX result begin
SyncTeX result end
";
        assert!(parse_forward_output(stdout).is_empty());
    }

    #[test]
    fn parse_inverse_output_normalizes_curdir_and_negative_column() {
        let stdout = "\
This is SyncTeX command line utility, version 1.5
SyncTeX result begin
Output:/tmp/paper.pdf
Input:/tmp/project/./sections/intro.tex
Line:42
Column:-1
Offset:0
Context:
SyncTeX result end
";

        let hit = parse_inverse_output(stdout).expect("should parse inverse hit");
        assert_eq!(
            hit,
            SyncTexInverseHit {
                path: PathBuf::from("/tmp/project/sections/intro.tex"),
                line: 42,
                column: 0,
            }
        );
    }

    #[test]
    fn parse_inverse_output_with_positive_column() {
        let stdout = "\
SyncTeX result begin
Input:/workspace/main.tex
Line:128
Column:14
SyncTeX result end
";

        let hit = parse_inverse_output(stdout).expect("should parse inverse hit");
        assert_eq!(
            hit,
            SyncTexInverseHit {
                path: PathBuf::from("/workspace/main.tex"),
                line: 128,
                column: 14,
            }
        );
    }

    #[test]
    fn parse_inverse_output_missing_fields_returns_none() {
        let stdout = "\
SyncTeX result begin
Output:/tmp/paper.pdf
SyncTeX result end
";
        assert_eq!(parse_inverse_output(stdout), None);
    }

    #[test]
    fn parse_tex_root_directive_variants() {
        assert_eq!(
            parse_tex_root_directive("% !TEX root = ../main.tex\n\\section{Intro}\n"),
            Some(PathBuf::from("../main.tex"))
        );
        assert_eq!(
            parse_tex_root_directive("%!tex   ROOT = \"thesis.tex\"\n"),
            Some(PathBuf::from("thesis.tex"))
        );
        assert_eq!(
            parse_tex_root_directive("\\documentclass{article}\n\\begin{document}\n"),
            None
        );
    }

    #[test]
    fn resolve_pdf_for_tex_same_dir_build_and_out() {
        let dir = tempdir().unwrap();
        let tex = dir.path().join("paper.tex");
        fs::write(&tex, "\\documentclass{article}").unwrap();

        assert_eq!(resolve_pdf_for_tex(&tex), None);

        // out/paper.pdf
        let out_dir = dir.path().join("out");
        fs::create_dir_all(&out_dir).unwrap();
        let out_pdf = out_dir.join("paper.pdf");
        fs::write(&out_pdf, b"%PDF-1.7").unwrap();
        assert_eq!(resolve_pdf_for_tex(&tex), Some(out_pdf));

        // build/paper.pdf takes precedence over out/paper.pdf
        let build_dir = dir.path().join("build");
        fs::create_dir_all(&build_dir).unwrap();
        let build_pdf = build_dir.join("paper.pdf");
        fs::write(&build_pdf, b"%PDF-1.7").unwrap();
        assert_eq!(resolve_pdf_for_tex(&tex), Some(build_pdf));

        // paper.pdf in same dir takes precedence over build/paper.pdf
        let same_dir_pdf = dir.path().join("paper.pdf");
        fs::write(&same_dir_pdf, b"%PDF-1.7").unwrap();
        assert_eq!(resolve_pdf_for_tex(&tex), Some(same_dir_pdf));
    }

    #[test]
    fn resolve_pdf_for_tex_follows_tex_root_directive() {
        let dir = tempdir().unwrap();
        let sections_dir = dir.path().join("sections");
        fs::create_dir_all(&sections_dir).unwrap();
        let build_dir = dir.path().join("build");
        fs::create_dir_all(&build_dir).unwrap();

        let root_pdf = build_dir.join("main.pdf");
        fs::write(&root_pdf, b"%PDF-1.7").unwrap();

        let chapter_tex = sections_dir.join("chapter1.tex");
        fs::write(
            &chapter_tex,
            "% !TEX root = ../main.tex\n\\chapter{Introduction}\n",
        )
        .unwrap();

        let resolved = resolve_pdf_for_tex(&chapter_tex).expect("should resolve via !TEX root");
        assert_eq!(
            fs::canonicalize(resolved).unwrap(),
            fs::canonicalize(root_pdf).unwrap()
        );
    }
}
