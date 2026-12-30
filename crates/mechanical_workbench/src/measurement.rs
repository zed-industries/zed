//! What the engine measures of the edges that are selected.

use anyhow::Result;
use engineering_workbench::camera::Vector;
use gpui::{SharedString, Task};
use serde::Deserialize;
use serde_json::{Value, json};
use ui::prelude::*;

use crate::{
    PartCanvas,
    picking::{Pick, PickedItem},
    step_inspector::row,
};

/// The command measures no more than two edges that are not round at a time.
const MOST_TOGETHER: usize = 2;

/// The sizes of the selected edges, and what they were asked for.
#[derive(Default)]
pub struct Measurement {
    edges: Vec<Value>,
    version: u64,
    answer: Option<Result<Sizes, SharedString>>,
    _ask: Option<Task<()>>,
}

#[derive(Debug, Default)]
struct Sizes {
    edges: Vec<EdgeSize>,
    distance: Option<f64>,
    angle: Option<f64>,
}

/// The reply to SolidCraft's `inspect.measure` command.
#[derive(Deserialize)]
struct Reply {
    items: Vec<EdgeSize>,
    distance_mm: Option<f64>,
    angle_deg: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct EdgeSize {
    length_mm: f64,
    radius: Option<f64>,
    diameter: Option<f64>,
    round: Option<String>,
}

impl EdgeSize {
    /// An arc is known by its radius and a full circle by its diameter.
    fn roundness(&self) -> Option<(&'static str, String)> {
        if self.round.as_deref() == Some("circle") {
            let diameter = self.diameter?;
            Some(("Diameter", format!("Ø {}", millimetres(diameter))))
        } else {
            let radius = self.radius?;
            Some(("Radius", format!("R {}", millimetres(radius))))
        }
    }
}

fn rounded(value: f64) -> f64 {
    (value * 1000.).round() / 1000.
}

fn millimetres(value: f64) -> String {
    format!("{} mm", rounded(value))
}

impl Sizes {
    fn rows(&self) -> Vec<(String, String)> {
        let mut rows = Vec::new();
        let is_one = self.edges.len() == 1;
        for (index, edge) in self.edges.iter().enumerate() {
            let name = |what: &str| match is_one {
                true => what.to_owned(),
                false => format!("{what} {}", index + 1),
            };
            rows.push((name("Length"), millimetres(edge.length_mm)));
            rows.extend(edge.roundness().map(|(what, size)| (name(what), size)));
        }
        if !is_one {
            let total = self.edges.iter().map(|edge| edge.length_mm).sum();
            rows.push(("Total Length".into(), millimetres(total)));
        }
        let distance = self.distance.map(millimetres);
        rows.extend(distance.map(|distance| ("Shortest Distance".into(), distance)));
        let angle = self.angle.map(|angle| format!("{}°", rounded(angle)));
        rows.extend(angle.map(|angle| ("Angle".into(), angle)));
        rows
    }
}

fn edge_of(pick: &Pick) -> Option<(Value, Vector)> {
    match &pick.item {
        PickedItem::Edge { point, body, .. } => Some((
            json!({ "type": "edge", "body": body.as_ref(), "point": point }),
            *point,
        )),
        _ => None,
    }
}

impl PartCanvas {
    /// The selected edges, unless the parts are not where the engine has them.
    fn edges_to_measure(&self) -> Vec<(Value, Vector)> {
        if self.is_playing() || self.motion.is_shown() || self.shows_exploded_view() {
            return Vec::new();
        }
        self.tools.selection.iter().filter_map(edge_of).collect()
    }

    /// Asks for the sizes of the selected edges, unless they are known.
    pub(crate) fn measure_selection(&mut self, cx: &mut Context<Self>) {
        let edges = self.edges_to_measure().into_iter();
        let edges: Vec<_> = edges.map(|(edge, _)| edge).collect();
        let version = self.scene_version;
        if edges == self.measurement.edges && version == self.measurement.version {
            return;
        }
        self.measurement = Measurement {
            edges: edges.clone(),
            version,
            ..Measurement::default()
        };
        if edges.is_empty() {
            return;
        }
        let Some(session) = self.session(cx) else {
            return;
        };
        let groups: Vec<_> = if edges.len() <= MOST_TOGETHER {
            vec![edges]
        } else {
            edges.into_iter().map(|edge| vec![edge]).collect()
        };
        let replies: Vec<_> = session.update(cx, |session, cx| {
            let ask =
                |items| session.query_as::<Reply>("inspect.measure", json!({ "items": items }), cx);
            groups.into_iter().map(ask).collect()
        });
        self.measurement._ask = Some(cx.spawn(async move |this, cx| {
            let sizes = async {
                let mut sizes = Sizes::default();
                for reply in replies {
                    let reply = reply.await?;
                    sizes.edges.extend(reply.items);
                    sizes.distance = reply.distance_mm;
                    sizes.angle = reply.angle_deg;
                }
                anyhow::Ok(sizes)
            };
            let answer = sizes.await.map_err(|error| format!("{error:#}").into());
            let shown = this.update(cx, |this, cx| {
                this.measurement.answer = Some(answer);
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the part closed before its edges were measured: {error}");
            }
        }));
    }

    /// The answer, if it still is about what is selected.
    fn measured(&self) -> Option<(&Result<Sizes, SharedString>, Vec<Vector>)> {
        let (edges, places): (Vec<_>, Vec<_>) = self.edges_to_measure().into_iter().unzip();
        let measurement = &self.measurement;
        let is_current = edges == measurement.edges && self.scene_version == measurement.version;
        let answer = measurement.answer.as_ref().filter(|_| is_current)?;
        Some((answer, places))
    }

    /// The length beside each selected edge.
    pub(crate) fn measured_labels(&self) -> Vec<(SharedString, Vector)> {
        let Some((Ok(sizes), places)) = self.measured() else {
            return Vec::new();
        };
        let labels = sizes.edges.iter().zip(places);
        labels
            .map(|(edge, place)| {
                let length = millimetres(edge.length_mm);
                let text = match edge.roundness() {
                    Some((_, size)) => format!("{length}, {size}"),
                    None => length,
                };
                (text.into(), place)
            })
            .collect()
    }

    pub(crate) fn render_measurement(&self, cx: &App) -> Option<AnyElement> {
        let (answer, places) = self.measured()?;
        let title = match places.len() {
            1 => "Edge".to_owned(),
            count => format!("{count} Edges"),
        };
        let mut rows = v_flex().w_full().gap_0p5().child(Label::new(title));
        match answer {
            Ok(sizes) => {
                for (name, value) in sizes.rows() {
                    let value = Label::new(value).size(LabelSize::Small);
                    rows = rows.child(row(name, value, cx));
                }
            }
            Err(error) => {
                let error = Label::new(error.clone()).size(LabelSize::Small);
                rows = rows.child(error.color(Color::Error));
            }
        }
        Some(rows.into_any_element())
    }

    #[cfg(test)]
    pub(crate) fn measured_rows(&self) -> Vec<(String, String)> {
        match self.measured() {
            Some((Ok(sizes), _)) => sizes.rows(),
            Some((Err(error), _)) => panic!("the edges were not measured: {error}"),
            None => Vec::new(),
        }
    }
}
