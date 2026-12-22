//! Render Mermaid diagrams to raster-safe SVG using the editor's colors and font.

mod render;

use anyhow::Result;
use gpui::Hsla;
use merman::theme::{Appearance, ThemeCompiler, ThemeSelection};

pub use render::render_to_svg;

#[derive(Debug, Clone)]
pub struct MermaidTheme {
    pub dark_mode: bool,
    pub font_family: String,
    pub background: Hsla,
    pub surface: Hsla,
    pub container: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub warning: Hsla,
    pub error: Hsla,
    pub accents: [Hsla; 8],
}

impl MermaidTheme {
    fn selection(&self) -> Result<ThemeSelection> {
        let appearance = if self.dark_mode {
            Appearance::Dark
        } else {
            Appearance::Light
        };
        // Theme v2 accepts up to eight family names, each at most 64 characters.
        let mut fonts: Vec<_> = self
            .font_family
            .split(',')
            .map(|name| name.trim().trim_matches(['"', '\'']))
            .filter(|name| {
                !name.is_empty()
                    && name.chars().count() <= 64
                    && !name.chars().any(char::is_control)
            })
            .take(7)
            .collect();
        if fonts.is_empty() {
            fonts.push("system-ui");
        }
        fonts.push("sans-serif");

        let document = serde_json::json!({
            "schema_version": 2,
            "seed": {
                "canvas": self.background,
                "surface": self.surface,
                "ink": self.text,
                "accent": self.accents[0],
                "warn": self.warning,
                "danger": self.error,
            },
            "roles": {
                "surface.node": self.surface,
                "surface.container": self.container,
                "stroke.border": self.border,
                "text.primary": self.text,
            },
            "typography": {
                "sans": fonts,
                "code_family": "sans",
                // Preserve Zed's label size and heading weight; Theme v2 defaults to 14px and 600.
                "base_size_px": 16,
                "title_weight": 700,
            },
            "form": { "edge_label_bg": "canvas" },
            "appearances": {
                (appearance.as_str()): {
                    "data": { "ink": self.accents, "fill": self.accents, "fill_ink": "auto" },
                },
            },
            "overrides": [{
                "families": ["flowchart", "state", "mindmap", "block", "architecture", "kanban"],
                "node_ordinal_palette": true,
            }],
        });
        let theme = ThemeCompiler::new()
            // Keep the editor's series fills, but let Merman adjust low-contrast strokes.
            // For example, Ayu Light's yellow is only 1.89:1 against its canvas.
            .with_auto_fix_contrast(true)
            .compile(&serde_json::from_value(document)?, Some(appearance))?;
        Ok(ThemeSelection::compiled(theme))
    }
}

/// Light editor palette for renderer tests.
#[cfg(any(test, feature = "test-support"))]
impl Default for MermaidTheme {
    fn default() -> Self {
        use gpui::rgb;
        Self {
            dark_mode: false,
            font_family: "IBM Plex Sans".to_string(),
            background: rgb(0xffffff).into(),
            surface: rgb(0xf8fafc).into(),
            container: rgb(0xf1f5f9).into(),
            border: rgb(0x94a3b8).into(),
            text: rgb(0x0f172a).into(),
            warning: rgb(0xb45309).into(),
            error: rgb(0xdc2626).into(),
            accents: [
                0x2563eb, 0x7c3aed, 0x0891b2, 0xb45309, 0x059669, 0xdb2777, 0x475569, 0xdc2626,
            ]
            .map(|color| rgb(color).into()),
        }
    }
}

/// Creates a renderer with the same bundled fonts as the diagram fixtures.
#[cfg(feature = "test-support")]
pub fn test_svg_renderer(
    platform: std::sync::Arc<dyn gpui::PlatformTextSystem>,
) -> gpui::SvgRenderer {
    use std::sync::Arc;

    let text_system = Arc::new(gpui::TextSystem::new(platform));
    text_system
        .add_fonts(vec![
            include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf")
                .as_slice()
                .into(),
            include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-SemiBold.ttf")
                .as_slice()
                .into(),
        ])
        .expect("failed to register diagram fonts");
    gpui::SvgRenderer::new(Arc::new(()), text_system)
}

#[cfg(test)]
fn svg_renderer() -> gpui::SvgRenderer {
    test_svg_renderer(gpui_platform::current_text_system())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn parse_svg(svg: &str) -> usvg::Tree {
        // usvg drops text nodes when it cannot resolve a font. CI need not have
        // the font requested by the test theme installed system-wide.
        let mut db = usvg::fontdb::Database::new();
        db.load_font_data(
            include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf").to_vec(),
        );
        db.load_font_data(
            include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-SemiBold.ttf").to_vec(),
        );
        db.set_sans_serif_family("IBM Plex Sans");
        let font_resolver = usvg::FontdbResolver::new(move || db);
        let resolvers = usvg::Resolvers {
            font: &font_resolver,
            ..usvg::Resolvers::default()
        };
        usvg::Tree::from_str(svg, &usvg::Options::default(), &resolvers)
            .expect("SVG parsing failed")
    }

    #[test]
    fn mermaid_diagram_with_mixed_weight_combining_marks_does_not_panic() {
        let zalgo = "Ne\u{0301}\u{0302}\u{0303}\u{0304}\u{0306}\u{0307}\u{0308}\u{030a}d";
        let source = format!("flowchart TD\n  A[\"**{zalgo}** {zalgo}\"]");
        let svg = render_to_svg(&source, &MermaidTheme::default(), &svg_renderer())
            .expect("mermaid diagram should render to SVG");
        parse_svg(&svg);
    }

    /// An ER diagram whose attribute-block tokens begin with a multibyte
    /// UTF-8 character (e.g. CJK type/field names) must not panic while the
    /// lexer probes for the two-character `PK`/`FK`/`UK` keys.
    #[test]
    fn er_multibyte_attribute_does_not_crash() {
        let source = "erDiagram\n顧客 {\n  文字列 名前\n}";
        let _ = render_to_svg(source, &MermaidTheme::default(), &svg_renderer());
    }

    /// A flowchart with mutually nested subgraphs (`A` contains `B` and `B`
    /// contains `A`) is an invalid containment cycle. Rendering it must return
    /// gracefully rather than overflowing the stack and aborting the process.
    #[test]
    fn cyclic_subgraphs_do_not_crash() {
        let source = "flowchart TD\n  subgraph A\n    B\n  end\n  subgraph B\n    A\n  end";
        let result = render_to_svg(source, &MermaidTheme::default(), &svg_renderer());
        if let Err(err) = result {
            let message = format!("{err:#}");
            assert!(
                message.contains("cycle"),
                "expected a cycle-related error, got: {message}"
            );
        }
    }
}
