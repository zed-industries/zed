//! What the simulator shows at one moment, and how it is painted.

use gpui::{
    App, Bounds, Font, FontWeight, Hsla, LineCap, PathBuilder, PathStyle, Pixels, Point, Rgba,
    SharedString, StrokeOptions, TextAlign, TextRun, TextSystem, Window, fill, point, px,
};
use serde::Deserialize;

/// Pieces of a line whose colour changes along it.
const GRADIENT_PIECES: usize = 8;
const ARC_PIECES: usize = 24;

#[derive(Debug, Deserialize)]
pub struct Frame {
    pub revision: u64,
    /// Turns positions of the circuit into pixels of the canvas.
    pub view: [f32; 6],
    drawing: Vec<f32>,
    texts: Vec<SharedString>,
    pub is_running: bool,
    pub time: SharedString,
    /// Why the simulator cannot go on.
    pub stopped: Option<SharedString>,
    pub loose_ends: usize,
    /// The class of the part that the next press places.
    pub placing: Option<SharedString>,
    pub hovered: Vec<SharedString>,
    pub selected: Vec<usize>,
    /// The selected part, if it is the only one.
    pub part: Option<Part>,
    pub scopes: Vec<Scope>,
    pub sliders: Vec<Slider>,
    pub options: Options,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Part {
    pub index: usize,
    pub name: SharedString,
    pub readings: Vec<SharedString>,
    pub values: Vec<PartValue>,
    pub can_scope: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PartValue {
    pub row: usize,
    pub name: SharedString,
    #[serde(flatten)]
    pub kind: ValueKind,
    pub can_slide: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ValueKind {
    Text {
        text: SharedString,
    },
    Switch {
        is_on: bool,
    },
    Choice {
        choices: Vec<SharedString>,
        chosen: i32,
    },
}

#[derive(Debug, Deserialize)]
pub struct Scope {
    pub title: SharedString,
    pub seconds_per_column: f64,
    /// The time between two lines of the grid.
    pub grid_step: f64,
    pub plots: Vec<Plot>,
}

#[derive(Debug, Deserialize)]
pub struct Plot {
    pub unit: SharedString,
    /// A value is at `middle - factor * (value + offset)` pixels from the top.
    pub middle: f32,
    pub factor: f32,
    pub offset: f32,
    /// The lowest and the highest value of each column, or nothing before the
    /// recording began.
    pub columns: Vec<[Option<f32>; 2]>,
    pub highest: SharedString,
    pub lowest: SharedString,
    pub frequency: Option<SharedString>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Slider {
    pub title: SharedString,
    pub text: SharedString,
    pub position: f32,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct Options {
    pub dots: f32,
    pub volts_check: f32,
    pub show_values: f32,
    pub speed_bar: f32,
    pub current_bar: f32,
}

/// The colours that stand for the ones CircuitJS draws with on black.
#[derive(Clone, Copy)]
pub struct Palette {
    pub text: Hsla,
    pub muted: Hsla,
    pub accent: Hsla,
    pub is_light: bool,
}

impl Palette {
    fn color(&self, rgb: [f32; 3]) -> Hsla {
        match rgb {
            [255., 255., 255.] => self.text,
            [192., 192., 192.] => self.muted,
            [0., 255., 255.] => self.accent,
            [r, g, b] => {
                // Bright colours cannot be read on a light background.
                let shade = if self.is_light { 0.7 } else { 1. } / 255.;
                Rgba {
                    r: r * shade,
                    g: g * shade,
                    b: b * shade,
                    a: 1.,
                }
                .into()
            }
        }
    }
}

type Position = [f32; 2];

/// One command of the drawing. The numbers of the commands are those of
/// `circuit_core::draw::op`.
#[derive(Debug, PartialEq)]
enum Command<'a> {
    Color([f32; 3]),
    NamedColor(usize),
    LineWidth(f32),
    Font {
        size: f32,
        is_bold: bool,
    },
    Line([f32; 4]),
    Rectangle([f32; 4]),
    FillRectangle([f32; 4]),
    Polygon {
        x: &'a [f32],
        y: &'a [f32],
    },
    FillPolygon {
        x: &'a [f32],
        y: &'a [f32],
    },
    FillOval([f32; 4]),
    Arc([f32; 5]),
    Text {
        text: usize,
        at: Position,
    },
    Save,
    Restore,
    Transform([f32; 6]),
    Dash([f32; 2]),
    Gradient([f32; 10]),
    AlignText {
        is_centered: bool,
    },
    TextBaseline {
        is_middle: bool,
    },
    Opacity(f32),
    /// Changes nothing here: round ends, and the clipping of scopes inside a
    /// circuit, which stay in their frame anyway.
    Other,
}

struct Commands<'a>(&'a [f32]);

impl<'a> Commands<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [f32]> {
        let (taken, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(taken)
    }

    fn numbers<const COUNT: usize>(&mut self) -> Option<[f32; COUNT]> {
        self.take(COUNT)?.try_into().ok()
    }

    fn corners(&mut self) -> Option<(&'a [f32], &'a [f32])> {
        let [count] = self.numbers()?;
        Some((self.take(count as usize)?, self.take(count as usize)?))
    }
}

impl<'a> Iterator for Commands<'a> {
    type Item = Command<'a>;

    /// Ends at the end of the drawing, and also at a command that is unknown.
    fn next(&mut self) -> Option<Command<'a>> {
        let [code] = self.numbers()?;
        Some(match code as u32 {
            1 => Command::Color(self.numbers()?),
            2 => {
                let [name] = self.numbers()?;
                // Nothing has the number -1, which stands for no colour.
                Command::NamedColor(if name < 0. { usize::MAX } else { name as usize })
            }
            3 => {
                let [width] = self.numbers()?;
                Command::LineWidth(width)
            }
            4 => {
                let [size, bold] = self.numbers()?;
                let is_bold = bold != 0.;
                Command::Font { size, is_bold }
            }
            5 => Command::Line(self.numbers()?),
            6 => Command::Rectangle(self.numbers()?),
            7 => Command::FillRectangle(self.numbers()?),
            8 => {
                let (x, y) = self.corners()?;
                Command::Polygon { x, y }
            }
            9 => {
                let (x, y) = self.corners()?;
                Command::FillPolygon { x, y }
            }
            10 => Command::FillOval(self.numbers()?),
            11 => Command::Arc(self.numbers()?),
            12 => {
                let [text, x, y] = self.numbers()?;
                let text = text as usize;
                Command::Text { text, at: [x, y] }
            }
            13 => Command::Save,
            14 => Command::Restore,
            15 => Command::Transform(self.numbers()?),
            16 => {
                self.take(1)?;
                Command::Other
            }
            17 => Command::Dash(self.numbers()?),
            18 => Command::Gradient(self.numbers()?),
            19 => {
                let [align] = self.numbers()?;
                let is_centered = align != 0.;
                Command::AlignText { is_centered }
            }
            20 => {
                let [baseline] = self.numbers()?;
                let is_middle = baseline != 0.;
                Command::TextBaseline { is_middle }
            }
            21 => {
                let [opacity] = self.numbers()?;
                Command::Opacity(opacity)
            }
            22 => {
                self.take(4)?;
                Command::Other
            }
            _ => return None,
        })
    }
}

#[derive(Clone)]
struct Pen {
    transform: [f32; 6],
    color: Hsla,
    gradient: Option<[f32; 10]>,
    opacity: f32,
    width: f32,
    dash: [f32; 2],
    text_size: f32,
    is_bold: bool,
    is_centered: bool,
    is_middle: bool,
}

/// Lines with the same colour and width, which are painted together.
struct Strokes {
    color: Hsla,
    width: Pixels,
    end: Point<Pixels>,
    path: PathBuilder,
}

struct Painter<'a> {
    origin: Point<Pixels>,
    palette: Palette,
    font: Font,
    pen: Pen,
    saved: Vec<Pen>,
    strokes: Option<Strokes>,
    window: &'a mut Window,
    cx: &'a mut App,
}

impl Frame {
    pub fn paint(
        &self,
        bounds: Bounds<Pixels>,
        palette: Palette,
        font: Font,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut painter = Painter {
            origin: bounds.origin,
            palette,
            font,
            pen: Pen {
                transform: self.view,
                color: palette.text,
                gradient: None,
                opacity: 1.,
                width: 1.,
                dash: [0.; 2],
                text_size: 12.,
                is_bold: false,
                is_centered: false,
                is_middle: false,
            },
            saved: Vec::new(),
            strokes: None,
            window,
            cx,
        };
        for command in Commands(&self.drawing) {
            painter.run(command, &self.texts);
        }
        painter.finish_strokes();
    }
}

impl Painter<'_> {
    fn run(&mut self, command: Command, texts: &[SharedString]) {
        match command {
            Command::Color(rgb) => self.set_color(self.palette.color(rgb)),
            Command::NamedColor(name) => {
                let named = texts
                    .get(name)
                    .and_then(|name| Rgba::try_from(name.as_ref()).ok());
                let rgb = named.map(|color| [color.r, color.g, color.b].map(|side| side * 255.));
                self.set_color(rgb.map_or(self.palette.muted, |rgb| self.palette.color(rgb)));
            }
            Command::LineWidth(width) => self.pen.width = width,
            Command::Font { size, is_bold } => {
                self.pen.text_size = size;
                self.pen.is_bold = is_bold;
            }
            Command::Line([x1, y1, x2, y2]) => self.line([x1, y1], [x2, y2]),
            Command::Rectangle([x, y, width, height]) => {
                let (right, bottom) = (x + width, y + height);
                let corners = [[x, y], [right, y], [right, bottom], [x, bottom], [x, y]];
                self.lines(corners);
            }
            Command::FillRectangle([x, y, width, height]) => self.fill([x, y], [width, height], 0.),
            Command::FillOval([x, y, width, height]) => {
                self.fill([x, y], [width, height], width.min(height) / 2.)
            }
            Command::Polygon { x, y } => {
                let corners = x.iter().copied().zip(y.iter().copied());
                let first = corners.clone().take(1);
                self.lines(corners.chain(first).map(<[f32; 2]>::from));
            }
            Command::FillPolygon { x, y } => {
                self.finish_strokes();
                let mut path = PathBuilder::fill();
                let corners = x.iter().zip(y);
                let corners: Vec<_> = corners.map(|(x, y)| self.on_canvas([*x, *y])).collect();
                path.add_polygon(&corners, true);
                self.paint_path(path, self.color());
            }
            Command::Arc([x, y, radius, start, end]) => {
                let step = (end - start) / ARC_PIECES as f32;
                self.lines((0..=ARC_PIECES).map(|piece| {
                    let (sine, cosine) = (start + step * piece as f32).sin_cos();
                    [x + radius * cosine, y + radius * sine]
                }));
            }
            Command::Text { text, at } => {
                if let Some(text) = texts.get(text) {
                    self.text(text.clone(), at);
                }
            }
            Command::Save => self.saved.push(self.pen.clone()),
            Command::Restore => {
                if let Some(pen) = self.saved.pop() {
                    self.pen = pen;
                }
            }
            Command::Transform(transform) => {
                self.pen.transform = combined(self.pen.transform, transform);
            }
            Command::Dash(dash) => {
                self.finish_strokes();
                self.pen.dash = dash;
            }
            Command::Gradient(gradient) => self.pen.gradient = Some(gradient),
            Command::AlignText { is_centered } => self.pen.is_centered = is_centered,
            Command::TextBaseline { is_middle } => self.pen.is_middle = is_middle,
            Command::Opacity(opacity) => self.pen.opacity = opacity,
            Command::Other => {}
        }
    }

    fn set_color(&mut self, color: Hsla) {
        self.pen.color = color;
        self.pen.gradient = None;
    }

    fn color(&self) -> Hsla {
        self.pen.color.opacity(self.pen.opacity)
    }

    fn scale(&self) -> f32 {
        let [a, b, ..] = self.pen.transform;
        a.hypot(b)
    }

    fn on_canvas(&self, position: Position) -> Point<Pixels> {
        let [x, y] = moved(self.pen.transform, position);
        self.origin + point(px(x), px(y))
    }

    fn lines(&mut self, corners: impl IntoIterator<Item = Position>) {
        let mut last = None;
        for corner in corners {
            if let Some(last) = last {
                self.line(last, corner);
            }
            last = Some(corner);
        }
    }

    fn line(&mut self, from: Position, to: Position) {
        let Some(gradient) = self.pen.gradient else {
            self.stroke(from, to, self.color());
            return;
        };
        let along = |share: f32| [0, 1].map(|side| from[side] + (to[side] - from[side]) * share);
        for piece in 0..GRADIENT_PIECES {
            let share = |piece: f32| along(piece / GRADIENT_PIECES as f32);
            let rgb = color_along(gradient, share(piece as f32 + 0.5));
            let color = self.palette.color(rgb).opacity(self.pen.opacity);
            self.stroke(share(piece as f32), share(piece as f32 + 1.), color);
        }
    }

    fn stroke(&mut self, from: Position, to: Position, color: Hsla) {
        let (start, end) = (self.on_canvas(from), self.on_canvas(to));
        let width = px((self.pen.width * self.scale()).max(1.));
        let is_joined = |strokes: &Strokes| strokes.color == color && strokes.width == width;
        if !self.strokes.as_ref().is_some_and(is_joined) {
            self.finish_strokes();
        }
        let dash = self.pen.dash.map(|length| px(length * self.scale()));
        let strokes = self.strokes.get_or_insert_with(|| {
            let mut path = PathBuilder::default().with_style(PathStyle::Stroke(StrokeOptions {
                line_width: width.into(),
                line_cap: LineCap::Round,
                ..StrokeOptions::default()
            }));
            if dash[0] > px(0.) {
                path = path.dash_array(&dash);
            }
            path.move_to(start);
            Strokes {
                color,
                width,
                end: start,
                path,
            }
        });
        if strokes.end != start {
            strokes.path.move_to(start);
        }
        strokes.path.line_to(end);
        strokes.end = end;
    }

    fn finish_strokes(&mut self) {
        if let Some(strokes) = self.strokes.take() {
            self.paint_path(strokes.path, strokes.color);
        }
    }

    fn paint_path(&mut self, path: PathBuilder, color: Hsla) {
        match path.build() {
            Ok(path) => self.window.paint_path(path, color),
            Err(error) => log::debug!("a part of the circuit cannot be drawn: {error}"),
        }
    }

    fn fill(&mut self, [x, y]: Position, [width, height]: [f32; 2], radius: f32) {
        self.finish_strokes();
        let one = self.on_canvas([x, y]);
        let other = self.on_canvas([x + width, y + height]);
        let corner = point(one.x.min(other.x), one.y.min(other.y));
        let opposite = point(one.x.max(other.x), one.y.max(other.y));
        let bounds = Bounds::from_corners(corner, opposite);
        let quad = fill(bounds, self.color()).corner_radii(px(radius * self.scale()));
        self.window.paint_quad(quad);
    }

    /// Texts stay upright, also in a part that is turned.
    fn text(&mut self, text: SharedString, at: Position) {
        self.finish_strokes();
        let size = px(self.pen.text_size * self.scale());
        if size < px(3.) || text.is_empty() {
            return;
        }
        // The text system takes one line only.
        let text = SharedString::from(text.replace('\n', " "));
        let mut font = self.font.clone();
        if self.pen.is_bold {
            font.weight = FontWeight::BOLD;
        }
        let run = TextRun {
            len: text.len(),
            font,
            color: self.color(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let text_system = self.window.text_system().clone();
        let line = text_system.shape_line(text, size, &[run], None);
        let at = self.on_canvas(at);
        let left = if self.pen.is_centered {
            at.x - line.width() / 2.
        } else {
            at.x
        };
        let (ascent, descent) = (line.ascent, line.descent);
        let top = if self.pen.is_middle {
            at.y - (ascent + descent) / 2.
        } else {
            at.y - ascent
        };
        let height = ascent + descent;
        let origin = point(left, top);
        if let Err(error) = line.paint(origin, height, TextAlign::Left, None, self.window, self.cx)
        {
            log::debug!("a text of the circuit cannot be drawn: {error:#}");
        }
    }
}

/// The transform that does `inner` first and then `outer`.
fn combined(outer: [f32; 6], inner: [f32; 6]) -> [f32; 6] {
    let [a, b, c, d, _, _] = outer;
    let [ia, ib, ic, id, x, y] = inner;
    let [x, y] = moved(outer, [x, y]);
    [
        a * ia + c * ib,
        b * ia + d * ib,
        a * ic + c * id,
        b * ic + d * id,
        x,
        y,
    ]
}

fn moved([a, b, c, d, e, f]: [f32; 6], [x, y]: Position) -> Position {
    [a * x + c * y + e, b * x + d * y + f]
}

fn color_along(gradient: [f32; 10], [x, y]: Position) -> [f32; 3] {
    let [x0, y0, x1, y1, r0, g0, b0, r1, g1, b1] = gradient;
    let (width, height) = (x1 - x0, y1 - y0);
    let length = width * width + height * height;
    let share = if length > 0. {
        (((x - x0) * width + (y - y0) * height) / length).clamp(0., 1.)
    } else {
        0.
    };
    [(r0, r1), (g0, g1), (b0, b1)].map(|(from, to)| (from + (to - from) * share).round())
}

/// The widths of the characters that labels have, for a text of size 1. The
/// simulator places the labels with them.
pub fn character_widths(
    font: &Font,
    text_system: &TextSystem,
) -> serde_json::Map<String, serde_json::Value> {
    let font = text_system.resolve_font(font);
    let measured = px(100.);
    (' '..='~')
        .chain("µμΩ°±".chars())
        .filter_map(|character| {
            let width = text_system.advance(font, measured, character).ok()?.width;
            Some((character.to_string(), (width / measured).into()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reads_the_commands_of_a_drawing() {
        let drawing = [
            1., 255., 0., 0., 2., -1., 8., 3., 1., 2., 3., 4., 5., 6., 16., 1., 12., 0., 7., 8.,
            13., 0., 5.,
        ];
        let commands: Vec<_> = Commands(&drawing).collect();
        assert_eq!(
            commands,
            [
                Command::Color([255., 0., 0.]),
                Command::NamedColor(usize::MAX),
                Command::Polygon {
                    x: &[1., 2., 3.],
                    y: &[4., 5., 6.]
                },
                Command::Other,
                Command::Text {
                    text: 0,
                    at: [7., 8.]
                },
                Command::Save,
            ]
        );
        // A drawing that was cut off ends early instead of failing.
        assert_eq!(Commands(&[9., 1000., 1.]).count(), 0);
        assert_eq!(Commands(&[5., 1.]).count(), 0);
    }

    #[test]
    fn test_transforms_follow_each_other() {
        let view = [2., 0., 0., 2., 10., 20.];
        let quarter_turn = [0., 1., -1., 0., 5., 5.];
        let position = [3., 4.];
        assert_eq!(
            moved(combined(view, quarter_turn), position),
            moved(view, moved(quarter_turn, position))
        );
    }

    #[test]
    fn test_colors_change_along_a_line() {
        let gradient = [0., 0., 10., 0., 0., 0., 0., 200., 100., 50.];
        assert_eq!(color_along(gradient, [5., 3.]), [100., 50., 25.]);
        assert_eq!(color_along(gradient, [90., 0.]), [200., 100., 50.]);
        assert_eq!(color_along([1.; 10], [1., 1.]), [1.; 3]);
    }
}
