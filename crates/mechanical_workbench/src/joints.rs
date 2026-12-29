//! The joints between the parts of a design, which a person moves with sliders.

use anyhow::Result;
use engineering_workbench::{SliderMove, slider};
use gpui::{Task, Window};
use serde::Deserialize;
use serde_json::json;
use ui::prelude::*;

use crate::PartCanvas;

/// How far a joint slides in each direction if it has no limits, in
/// millimetres.
const FREE_TRAVEL: f64 = 100.;

/// The reply to SolidCraft's `joint.list` command.
#[derive(Deserialize)]
struct JointList {
    joints: Vec<JointEntry>,
    #[serde(default)]
    origins: Vec<JointOrigin>,
}

#[derive(Deserialize)]
struct JointOrigin {
    name: SharedString,
}

#[derive(Deserialize)]
struct JointEntry {
    id: u64,
    name: SharedString,
    #[serde(default)]
    suppressed: bool,
    #[serde(default)]
    values: Vec<ValueEntry>,
}

#[derive(Deserialize)]
struct ValueEntry {
    name: SharedString,
    unit: SharedString,
    value: f64,
    #[serde(default)]
    limits: Option<Limits>,
}

#[derive(Clone, Copy, Default, Deserialize)]
struct Limits {
    min: Option<f64>,
    max: Option<f64>,
}

/// One way in which a joint moves.
#[derive(Clone, Debug, PartialEq)]
pub struct JointValue {
    pub joint: u64,
    /// Which of the values of the joint it is.
    pub index: usize,
    pub title: SharedString,
    pub unit: SharedString,
    pub value: f64,
    pub lowest: f64,
    pub highest: f64,
}

impl JointValue {
    fn position(&self) -> f32 {
        ((self.value - self.lowest) / (self.highest - self.lowest)) as f32
    }

    fn value_at(&self, position: f32) -> f64 {
        let value = self.lowest + (self.highest - self.lowest) * f64::from(position);
        (value * 10.).round() / 10.
    }

    fn text(&self) -> String {
        match self.unit.as_ref() {
            "deg" => format!("{:.1}°", self.value),
            unit => format!("{:.1} {unit}", self.value),
        }
    }
}

impl JointList {
    fn values(self) -> Vec<JointValue> {
        let mut values = Vec::new();
        for joint in self.joints.into_iter().filter(|joint| !joint.suppressed) {
            let has_several = joint.values.len() > 1;
            for (index, entry) in joint.values.into_iter().enumerate() {
                let is_angle = entry.unit == "deg";
                let limits = entry.limits.unwrap_or_default();
                let free = if is_angle { 180. } else { FREE_TRAVEL };
                let mut value = entry.value;
                if is_angle && limits.min.is_none() && limits.max.is_none() {
                    // A joint that went round several times is where it was.
                    value = (value + 180.).rem_euclid(360.) - 180.;
                }
                let lowest = limits.min.unwrap_or(value.min(-free));
                let highest = limits.max.unwrap_or(value.max(free));
                if highest <= lowest {
                    continue;
                }
                values.push(JointValue {
                    joint: joint.id,
                    index,
                    title: if has_several {
                        format!("{} {}", joint.name, entry.name).into()
                    } else {
                        joint.name.clone()
                    },
                    unit: entry.unit,
                    value,
                    lowest,
                    highest,
                });
            }
        }
        values
    }
}

/// A move of a joint that waits until the engine has made the last one.
#[derive(Clone, Copy, Debug)]
struct Drive {
    joint: u64,
    index: usize,
    value: f64,
    is_first: bool,
}

#[derive(Default)]
pub struct Joints {
    names: Vec<SharedString>,
    /// The places that a person marked for joints.
    origins: Vec<SharedString>,
    values: Vec<JointValue>,
    is_driving: bool,
    next: Option<Drive>,
    _load: Option<Task<()>>,
}

impl Joints {
    pub fn names(&self) -> Vec<SharedString> {
        self.names.clone()
    }

    pub fn origins(&self) -> Vec<SharedString> {
        self.origins.clone()
    }

    pub fn values(&self) -> &[JointValue] {
        &self.values
    }
}

impl PartCanvas {
    /// Reads where the joints are, after the design changed.
    pub(crate) fn load_joints(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            self.joints = Joints::default();
            return;
        };
        let list = session.update(cx, |session, cx| {
            session.query_as::<JointList>("joint.list", json!({}), cx)
        });
        self.joints._load = Some(cx.spawn(async move |this, cx| {
            let list: Result<JointList> = list.await;
            let shown = this.update(cx, |this, cx| {
                this.joints.names.clear();
                this.joints.origins.clear();
                this.joints.values = match list {
                    Ok(list) => {
                        let names = list.joints.iter().map(|joint| joint.name.clone());
                        this.joints.names = names.collect();
                        let origins = list.origins.iter().map(|origin| origin.name.clone());
                        this.joints.origins = origins.collect();
                        list.values()
                    }
                    Err(error) => {
                        log::warn!("could not read the joints: {error:#}");
                        Vec::new()
                    }
                };
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its joints were read: {error}");
            }
        }));
    }

    fn drive(&mut self, mut drive: Drive, cx: &mut Context<Self>) {
        // The start of a drag makes the step to undo, so it must not be lost
        // when a later move replaces one that waits.
        drive.is_first |= self.joints.next.is_some_and(|next| next.is_first);
        self.joints.next = Some(drive);
        self.send_drive(cx);
    }

    fn send_drive(&mut self, cx: &mut Context<Self>) {
        if self.joints.is_driving {
            return;
        }
        let Some(drive) = self.joints.next.take() else {
            return;
        };
        self.joints.is_driving = true;
        let arguments = json!({
            "joint": drive.joint,
            "index": drive.index,
            "value": drive.value,
            "is_same_drag": !drive.is_first,
        });
        let driven = self
            .design
            .update(cx, |design, cx| design.change("joint.drive", arguments, cx));
        cx.spawn(async move |this, cx| {
            driven.await;
            let next = this.update(cx, |this, cx| {
                this.joints.is_driving = false;
                this.send_drive(cx);
            });
            if let Err(error) = next {
                log::debug!("the design closed while a joint moved: {error}");
            }
        })
        .detach();
    }

    pub(crate) fn render_joints(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.joints.values.is_empty() || self.active_plane().is_some() {
            return None;
        }
        let mut rows = v_flex()
            .w_full()
            .gap_2()
            .child(ui::Divider::horizontal())
            .child(Label::new("Joints"));
        for (place, value) in self.joints.values.iter().enumerate() {
            let this = cx.weak_entity();
            let moved = value.clone();
            let on_move = move |SliderMove { position, is_first }: SliderMove,
                                _: &mut Window,
                                cx: &mut App| {
                let drive = Drive {
                    joint: moved.joint,
                    index: moved.index,
                    value: moved.value_at(position),
                    is_first,
                };
                if let Err(error) = this.update(cx, |this, cx| this.drive(drive, cx)) {
                    log::debug!("the design closed while a joint moved: {error}");
                }
            };
            let name = Label::new(value.title.clone()).size(LabelSize::Small);
            rows = rows.child(
                v_flex()
                    .w_full()
                    .child(
                        h_flex()
                            .w_full()
                            .gap_1()
                            .child(div().flex_1().min_w_0().child(name.truncate()))
                            .child(Label::new(value.text()).size(LabelSize::Small)),
                    )
                    .child(
                        div()
                            .debug_selector(|| format!("joint-{place}"))
                            .w_full()
                            .child(slider(("joint", place), value.position(), on_move, cx)),
                    ),
            );
        }
        Some(rows.into_any_element())
    }

    #[cfg(test)]
    pub(crate) fn joint_values(&self) -> Vec<f64> {
        self.joints.values.iter().map(|value| value.value).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_joints_move_within_their_limits() {
        let list: JointList = serde_json::from_value(json!({ "joints": [
            { "id": 4, "name": "A", "values": [
                { "name": "angle", "unit": "deg", "value": -200., "limits": null },
            ] },
            { "id": 5, "name": "B", "values": [
                { "name": "angle", "unit": "deg", "value": 0., "limits": [-10., 30.] },
                { "name": "slide", "unit": "mm", "value": 150., "limits": null },
            ] },
            { "id": 6, "name": "C", "suppressed": true, "values": [
                { "name": "angle", "unit": "deg", "value": 0., "limits": null },
            ] },
        ] }))
        .unwrap();
        let values = list.values();
        let titles: Vec<_> = values.iter().map(|value| value.title.as_ref()).collect();
        assert_eq!(titles, ["A", "B angle", "B slide"]);
        assert_eq!(values[0].text(), "160.0°");
        assert_eq!(values[1].position(), 0.25);
        assert_eq!(values[1].value_at(1.), 30.);
        assert_eq!((values[2].lowest, values[2].highest), (-100., 150.));
    }
}
