//! Draws the flow in the wind tunnel.

use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use gpui::{
    Bounds, Corners, ImageFrame, PathBuilder, Pixels, Point, RenderImage, Window, fill, point, size,
};
use serde::{Deserialize, Deserializer, de::Error as _};
use ui::prelude::*;

const SMOKE_SIZE: Pixels = px(2.);

#[derive(Debug, Deserialize)]
pub struct Flow {
    width: u32,
    height: u32,
    view: View,
    /// One value for each cell, from the top.
    #[serde(deserialize_with = "from_hexadecimal")]
    cells: Vec<u8>,
    outline: Vec<[f32; 2]>,
    smoke: Vec<[f32; 2]>,
    angle: f64,
    /// Of the picture. The real one is mostly higher.
    reynolds: f64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub enum View {
    Speed,
    Pressure,
    Swirl,
    Turbulence,
}

pub fn from_hexadecimal<'a, D: Deserializer<'a>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    let text = String::deserialize(deserializer)?;
    let digit = |digit: u8| {
        let value = char::from(digit).to_digit(16);
        value.ok_or_else(|| D::Error::custom("a cell is not a number"))
    };
    let pairs = text.as_bytes().chunks(2);
    let cells = pairs.map(|pair| {
        let value = pair
            .iter()
            .try_fold(0, |value, next| Ok(value * 16 + digit(*next)?))?;
        u8::try_from(value).map_err(D::Error::custom)
    });
    cells.collect()
}

type Rgb = [f32; 3];

/// From slow to fast. It gets lighter all the way, so it also works for
/// people who cannot tell colors apart.
const RISING: [Rgb; 5] = [
    [68., 1., 84.],
    [59., 82., 139.],
    [33., 145., 140.],
    [94., 201., 98.],
    [253., 231., 37.],
];
/// From low to high, with nothing special in the middle.
const AROUND: [Rgb; 5] = [
    [33., 102., 172.],
    [146., 197., 222.],
    [235., 235., 235.],
    [244., 165., 130.],
    [178., 24., 43.],
];

fn between(stops: &[Rgb; 5], share: f32) -> Rgb {
    let place = share.clamp(0., 1.) * (stops.len() - 1) as f32;
    let index = (place as usize).min(stops.len() - 2);
    let part = place - index as f32;
    std::array::from_fn(|channel| {
        let (one, other) = (stops[index][channel], stops[index + 1][channel]);
        one + (other - one) * part
    })
}

/// Not from the theme, because it has to stand out from the colors of the flow.
const OUTLINE_COLOR: u32 = 0xff3b30;
const OUTLINE_WIDTH: Pixels = px(1.25);

impl View {
    pub fn color(self, value: u8) -> Rgb {
        let share = f32::from(value) / 255.;
        match self {
            Self::Speed | Self::Turbulence => between(&RISING, share),
            // The pressure of the free flow is at two thirds.
            Self::Pressure if share < 2. / 3. => between(&AROUND, share * 0.75),
            Self::Pressure => between(&AROUND, 0.5 + (share - 2. / 3.) * 1.5),
            Self::Swirl => between(&AROUND, share),
        }
    }

    /// What the ends of the colors mean.
    fn ends(self) -> [&'static str; 2] {
        match self {
            Self::Speed => ["Still", "Twice the speed"],
            Self::Pressure => ["Suction", "Pressure"],
            Self::Swirl => ["Clockwise", "Counterclockwise"],
            Self::Turbulence => ["Even", "Turbulent"],
        }
    }
}

impl Flow {
    pub fn image(&self) -> Result<Arc<RenderImage>> {
        let mut pixels = Vec::with_capacity(self.cells.len() * 4);
        for cell in &self.cells {
            let [red, green, blue] = self.view.color(*cell).map(|channel| channel as u8);
            pixels.extend([blue, green, red, 255]);
        }
        let frame = ImageFrame::from_bgra(self.width, self.height, pixels, Duration::ZERO)
            .context("the picture of the flow is not complete")?;
        Ok(Arc::new(RenderImage::from_frames([frame])))
    }

    pub fn paint(
        &self,
        image: Arc<RenderImage>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &App,
    ) {
        let (width, height) = (self.width as f32, self.height as f32);
        let scale =
            (f32::from(bounds.size.width) / width).min(f32::from(bounds.size.height) / height);
        let shown =
            Bounds::centered_at(bounds.center(), size(px(width * scale), px(height * scale)));
        if let Err(error) = window.paint_image(shown, shown, Corners::default(), image, 0, false) {
            log::debug!("the flow cannot be drawn: {error:#}");
        }
        // Cells are at the middle of their squares.
        let on_screen = |[x, y]: [f32; 2]| -> Point<Pixels> {
            shown.origin + point(px((x + 0.5) * scale), px((y + 0.5) * scale))
        };
        let smoke = gpui::white().opacity(0.75);
        for place in &self.smoke {
            let dot = Bounds::centered_at(on_screen(*place), size(SMOKE_SIZE, SMOKE_SIZE));
            window.paint_quad(fill(dot, smoke).corner_radii(SMOKE_SIZE / 2.));
        }
        let outline: Vec<_> = self.outline.iter().map(|point| on_screen(*point)).collect();
        let mut path = PathBuilder::fill();
        path.add_polygon(&outline, true);
        match path.build() {
            Ok(path) => window.paint_path(path, cx.theme().colors().editor_background),
            Err(error) => log::debug!("the section cannot be drawn: {error}"),
        }
        let mut path = PathBuilder::stroke(OUTLINE_WIDTH);
        path.add_polygon(&outline, true);
        match path.build() {
            Ok(path) => window.paint_path(path, gpui::rgb(OUTLINE_COLOR)),
            Err(error) => log::debug!("the outline cannot be drawn: {error}"),
        }
    }

    pub fn render_legend(&self, cx: &App) -> impl IntoElement + use<> {
        let note = format!(
            "Drawn at a Reynolds number of {:.0}, so the flow comes off the surface sooner than on the real part. The numbers do not use this picture.",
            self.reynolds
        );
        let angle = format!("at {:.1}°", self.angle);
        let ends = self.view.ends().map(SharedString::from);
        render_legend(self.view, ends, Some(angle.into()), note.into(), cx)
    }
}

/// What the colors of a tunnel mean, in its corner.
pub fn render_legend(
    view: View,
    [start, end]: [SharedString; 2],
    detail: Option<SharedString>,
    note: SharedString,
    cx: &App,
) -> impl IntoElement + use<> {
    let steps = (0..=16_u8).map(|step| {
        let [red, green, blue] = view.color(step.saturating_mul(15).saturating_add(step / 2));
        let color = gpui::Rgba {
            r: red / 255.,
            g: green / 255.,
            b: blue / 255.,
            a: 1.,
        };
        div().w(px(6.)).h(px(8.)).bg(color)
    });
    let small = |text: SharedString| Label::new(text).size(LabelSize::XSmall);
    v_flex()
        .absolute()
        .left_2()
        .bottom_2()
        .max_w_96()
        .px_2()
        .py_1()
        .gap_0p5()
        .elevation_2(cx)
        .child(
            h_flex()
                .gap_1()
                .child(small(start))
                .child(h_flex().children(steps))
                .child(small(end))
                .children(detail.map(|detail| small(detail).color(Color::Muted))),
        )
        .child(small(note).color(Color::Muted))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn test_reads_the_cells_of_a_picture() {
        let flow = |cells: &str| {
            serde_json::from_value::<Flow>(json!({
                "width": 2, "height": 1, "view": "Speed", "cells": cells,
                "outline": [], "smoke": [], "angle": 4, "reynolds": 2000,
            }))
        };
        let shown = flow("00ff").unwrap();
        assert_eq!(shown.cells, [0, 255]);
        let image = shown.image().unwrap();
        // Blue comes first.
        assert_eq!(
            image.as_bytes(0).unwrap(),
            [84, 1, 68, 255, 37, 231, 253, 255]
        );
        assert!(flow("00").unwrap().image().is_err());
        assert!(flow("0g").is_err());
    }

    #[test]
    fn test_the_free_flow_has_no_color() {
        assert!(View::Pressure.color(170)[0] > 230.);
        assert!(View::Swirl.color(127)[0] > 230.);
    }
}
