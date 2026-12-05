use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use gpui::{Hsla, SvgRenderer, rgb};
use mermaid_render::{MermaidTheme, render_to_svg};

const GALLERY: &str = include_str!("gallery.md");

fn dark_theme() -> MermaidTheme {
    MermaidTheme {
        dark_mode: true,
        font_family: "system-ui".into(),
        background: rgb(0x282c33).into(),
        surface: rgb(0x2f343e).into(),
        container: rgb(0x363c46).into(),
        border: rgb(0x464b57).into(),
        text: rgb(0xdce0e5).into(),
        warning: rgb(0xe5c07b).into(),
        error: rgb(0xe06c75).into(),
        accents: [
            0x74ade8, 0xbe5046, 0xbf956a, 0xb477cf, 0x6eb4bf, 0xd07277, 0xdec184, 0xa1c181,
        ]
        .map(|color| rgb(color).into()),
    }
}

fn check_svg_attributes(svg: &str) -> Result<()> {
    for invalid in ["NaN", "fill: ;", "fill:;", "stroke: ;", "stroke:;"] {
        ensure!(!svg.contains(invalid), "invalid SVG value: {invalid}");
    }
    let document = usvg::roxmltree::Document::parse(svg)?;
    for attribute in document.descendants().flat_map(|node| node.attributes()) {
        let name = attribute.name();
        if matches!(
            name,
            "fill"
                | "stroke"
                | "width"
                | "height"
                | "x"
                | "y"
                | "cx"
                | "cy"
                | "r"
                | "rx"
                | "ry"
                | "stroke-width"
        ) {
            ensure!(
                !attribute.value().trim().is_empty(),
                "empty SVG attribute: {name}"
            );
        }
        if matches!(name, "width" | "height") {
            ensure!(
                !attribute.value().ends_with("px"),
                "unexpected unit on {name}"
            );
        }
    }
    Ok(())
}

fn gallery_diagrams(markdown: &str) -> Vec<String> {
    markdown
        .replace("\r\n", "\n")
        .split("```mermaid\n")
        .skip(1)
        .map(|block| {
            block
                .split_once("\n```")
                .expect("unclosed diagram in gallery.md")
                .0
                .to_owned()
        })
        .collect()
}

#[test]
fn gallery_accepts_windows_line_endings() {
    let lf = GALLERY.replace("\r\n", "\n");
    let crlf = lf.replace('\n', "\r\n");
    assert_eq!(gallery_diagrams(&crlf), gallery_diagrams(&lf));
}

#[test]
fn all_diagram_families_rasterize_in_light_and_dark_themes() -> Result<()> {
    let renderer = SvgRenderer::new(Arc::new(()));
    let diagrams = gallery_diagrams(GALLERY);
    assert_eq!(
        diagrams.len(),
        38,
        "34 families, including five C4 variants"
    );
    for theme in [MermaidTheme::default(), dark_theme()] {
        for source in &diagrams {
            let svg = render_to_svg(source, &theme, &renderer).with_context(|| source.clone())?;
            check_svg_attributes(&svg).with_context(|| source.clone())?;
            let frame = renderer.render_single_frame(svg.as_bytes(), 1.0)?;
            let mut pixels = frame.as_bytes(0).context("missing frame")?.chunks_exact(4);
            let first = pixels.next().context("empty raster")?;
            ensure!(
                pixels.any(|pixel| pixel != first),
                "blank diagram: {source}"
            );
        }
    }
    assert!(render_to_svg("not-a-diagram", &dark_theme(), &renderer).is_err());
    Ok(())
}

fn bgra(color: Hsla) -> [u8; 4] {
    let gpui::Rgba { r, g, b, a } = color.into();
    [b, g, r, a].map(|channel| (channel * 255.0).round() as u8)
}

#[test]
fn editor_palette_is_painted_across_families() -> Result<()> {
    let renderer = SvgRenderer::new(Arc::new(()));
    for theme in [MermaidTheme::default(), dark_theme()] {
        for (source, fills) in [
            ("flowchart LR\nA --> B", &theme.accents[..2]),
            ("stateDiagram-v2\nIdle --> Processing", &theme.accents[..2]),
            (
                "C4Context\nPerson(u, \"Reader\")\nSystem(s, \"Catalog\")\nRel(u, s, \"Reads\")",
                &theme.accents[..2],
            ),
            (
                "C4Component\nComponent_Ext(api, \"Catalog\", \"HTTP\")",
                std::slice::from_ref(&theme.surface),
            ),
        ] {
            let svg = render_to_svg(source, &theme, &renderer)?;
            let frame = renderer.render_single_frame(svg.as_bytes(), 1.0)?;
            let bytes = frame.as_bytes(0).context("missing frame")?;
            for &fill in fills {
                let expected = bgra(fill);
                ensure!(
                    bytes.chunks_exact(4).any(|pixel| pixel == expected),
                    "{source}: missing {expected:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn radar_repairs_low_contrast_strokes_without_recoloring_fills() -> Result<()> {
    use merman::theme::Color;

    fn stroke_for_fill(group: &usvg::Group, fill: usvg::Color) -> Option<Color> {
        group.children().iter().find_map(|node| match node {
            usvg::Node::Group(child) => stroke_for_fill(child, fill),
            usvg::Node::Path(path) => match (path.fill()?.paint(), path.stroke()?.paint()) {
                (usvg::Paint::Color(interior), usvg::Paint::Color(ink)) if *interior == fill => {
                    Some(Color::rgb(ink.red, ink.green, ink.blue))
                }
                _ => None,
            },
            _ => None,
        })
    }

    let mut theme = MermaidTheme {
        background: rgb(0xfcfcfc).into(),
        ..MermaidTheme::default()
    };
    theme.accents[0] = rgb(0xf1ad49).into(); // Ayu Light: 1.89:1 against the canvas.
    theme.accents[1] = rgb(0xa37acc).into();
    let source = "radar-beta\naxis a[\"A\"], b[\"B\"], c[\"C\"]\ncurve x[\"X\"]{1, 2, 3}\ncurve y[\"Y\"]{3, 1, 2}\nshowLegend false";
    let svg = render_to_svg(source, &theme, &SvgRenderer::new(Arc::new(())))?;
    let tree = usvg::Tree::from_str(&svg, &usvg::Options::default())?;
    let ink = stroke_for_fill(tree.root(), usvg::Color::new_rgb(0xf1, 0xad, 0x49))
        .context("missing original yellow fill")?;
    let contrast = ink.contrast(Color::rgb(0xfc, 0xfc, 0xfc));
    assert!(contrast >= 3.0, "yellow series stroke {ink}: {contrast}:1");
    assert_eq!(
        stroke_for_fill(tree.root(), usvg::Color::new_rgb(0xa3, 0x7a, 0xcc)),
        Some(Color::rgb(0xa3, 0x7a, 0xcc))
    );
    Ok(())
}

#[test]
fn generics_not_double_escaped() -> Result<()> {
    let svg = render_to_svg(
        "classDiagram\n    class Shelter {\n        -List~Animal~ animals\n        +adopt(Animal a) bool\n    }",
        &dark_theme(),
        &SvgRenderer::new(Arc::new(())),
    )?;
    assert!(!svg.contains("&amp;lt;") && !svg.contains("&amp;gt;"));
    Ok(())
}
