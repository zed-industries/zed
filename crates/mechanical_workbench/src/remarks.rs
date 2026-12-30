//! What people write on a part: notes, tolerances, and marks for a review.

use engineering_workbench::camera::Vector;
use gpui::Task;
use serde::Deserialize;
use serde_json::{Value, json};
use ui::{Tooltip, prelude::*};

use crate::PartCanvas;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Note,
    Datum,
    Tolerance,
    /// A mark for a review, and whether somebody still has to look at it.
    Mark {
        is_open: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
struct Remark {
    kind: Kind,
    id: u64,
    text: SharedString,
    at: Option<Vector>,
    /// Why it no longer fits the part.
    trouble: Option<SharedString>,
}

#[derive(Default)]
pub struct Remarks {
    remarks: Vec<Remark>,
    _load: Option<Task<()>>,
}

fn listed<'a>(reply: &'a Value, name: &str) -> impl Iterator<Item = &'a Value> {
    reply[name].as_array().into_iter().flatten()
}

fn text(value: &Value) -> SharedString {
    SharedString::new(value.as_str().unwrap_or_default())
}

fn point(value: &Value) -> Option<Vector> {
    Vector::deserialize(value).ok()
}

/// Puts the replies of `note.list`, `annotation.list` and `markup.list` in one
/// list.
fn read(notes: &Value, annotations: &Value, marks: &Value) -> Vec<Remark> {
    let notes = listed(notes, "notes").filter_map(|note| {
        Some(Remark {
            kind: Kind::Note,
            id: note["id"].as_u64()?,
            text: text(&note["text"]),
            at: point(&note["anchor"]).filter(|_| note["hidden"] != true),
            trouble: None,
        })
    });
    let annotations = listed(annotations, "items").filter_map(|item| {
        let kind = match item["kind"].as_str()? {
            "datum" => Kind::Datum,
            "frame" => Kind::Tolerance,
            _ => return None,
        };
        let is_ok = item["status"] == "ok";
        Some(Remark {
            kind,
            id: item["id"].as_u64()?,
            text: text(&item["text"]),
            at: point(&item["record"]["controls"]["face"]["at"]).filter(|_| is_ok),
            trouble: (!is_ok).then(|| "Its face is gone".into()),
        })
    });
    let marks = listed(marks, "markups").filter_map(|mark| {
        let found = &mark["found"];
        let is_gone = found["state"] == "gone";
        Some(Remark {
            kind: Kind::Mark {
                is_open: mark["status"] == "open",
            },
            id: mark["id"].as_u64()?,
            text: text(&mark["note"]),
            at: point(&found["at"]).or_else(|| point(&mark["anchor"]["at"])),
            trouble: is_gone.then(|| "Its place is gone".into()),
        })
    });
    notes.chain(annotations).chain(marks).collect()
}

impl PartCanvas {
    pub(crate) fn load_remarks(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            self.remarks = Remarks::default();
            return;
        };
        let lists = ["note.list", "annotation.list", "markup.list"]
            .map(|command| session.update(cx, |session, cx| session.query(command, json!({}), cx)));
        self.remarks._load = Some(cx.spawn(async move |this, cx| {
            let mut replies = Vec::new();
            for list in lists {
                replies.push(list.await.unwrap_or_else(|error| {
                    log::warn!("could not read what is written on the part: {error:#}");
                    Value::Null
                }));
            }
            let shown = this.update(cx, |this, cx| {
                if let [notes, annotations, marks] = replies.as_slice() {
                    this.remarks.remarks = read(notes, annotations, marks);
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its notes were read: {error}");
            }
        }));
    }

    /// What stands beside the part, except for marks that are dealt with.
    pub(crate) fn remark_labels(&self) -> Vec<(SharedString, Vector)> {
        let remarks = self.remarks.remarks.iter();
        let shown = remarks.filter(|it| it.kind != Kind::Mark { is_open: false });
        shown
            .filter_map(|remark| Some((remark.text.clone(), remark.at?)))
            .collect()
    }

    fn remove_remark(&mut self, remark: &Remark, cx: &mut Context<Self>) {
        let (command, name) = match remark.kind {
            Kind::Note => ("note.delete", "note"),
            Kind::Datum => ("annotation.datum.delete", "datum"),
            Kind::Tolerance => ("annotation.frame.delete", "frame"),
            Kind::Mark { .. } => ("markup.delete", "markup"),
        };
        self.change(command, json!({ name: remark.id }), cx);
    }

    pub(crate) fn render_remarks(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.remarks.remarks.is_empty() || self.active_plane().is_some() {
            return None;
        }
        let rows = self.remarks.remarks.iter().enumerate();
        let rows = rows.map(|(index, remark)| {
            let (icon, title) = match remark.kind {
                Kind::Note => (IconName::Pencil, "Note"),
                Kind::Datum => (IconName::Crosshair, "Datum"),
                Kind::Tolerance => (IconName::Crosshair, "Tolerance"),
                Kind::Mark { is_open: true } => (IconName::Chat, "To Review"),
                Kind::Mark { is_open: false } => (IconName::Check, "Reviewed"),
            };
            let small = |text: SharedString| Label::new(text).size(LabelSize::Small);
            let removed = remark.clone();
            let review = match remark.kind {
                Kind::Mark { is_open } => Some((remark.id, is_open)),
                _ => None,
            };
            h_flex()
                .w_full()
                .gap_1()
                .items_start()
                .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(small(remark.text.clone()))
                        .child(small(title.into()).color(Color::Muted))
                        .children(
                            remark
                                .trouble
                                .clone()
                                .map(|trouble| small(trouble).color(Color::Warning)),
                        ),
                )
                .children(review.map(|(id, is_open)| {
                    let (icon, tip) = if is_open {
                        (IconName::Check, "Mark as Done")
                    } else {
                        (IconName::Undo, "Open Again")
                    };
                    div()
                        .debug_selector(|| format!("remark-review-{index}"))
                        .child(
                            IconButton::new(("remark-review", index), icon)
                                .icon_size(IconSize::XSmall)
                                .tooltip(Tooltip::text(tip))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let (command, arguments) = if is_open {
                                        // The engine wants to know what was done.
                                        let done = json!({ "markup": id, "reason": "Done" });
                                        ("markup.resolve", done)
                                    } else {
                                        ("markup.reopen", json!({ "markup": id }))
                                    };
                                    this.change(command, arguments, cx);
                                })),
                        )
                }))
                .child(
                    IconButton::new(("remark-remove", index), IconName::Trash)
                        .icon_size(IconSize::XSmall)
                        .tooltip(Tooltip::text("Delete"))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.remove_remark(&removed, cx)),
                        ),
                )
        });
        let rows: Vec<_> = rows.collect();
        Some(
            v_flex()
                .w_full()
                .gap_1()
                .child(ui::Divider::horizontal())
                .child(Label::new("Notes and Tolerances"))
                .children(rows)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reads_what_is_written_on_a_part() {
        let remarks = read(
            &json!({ "notes": [
                { "id": 4, "text": "Deburr", "anchor": [0., 0., 5.], "hidden": false },
            ] }),
            &json!({ "items": [
                { "id": 6, "kind": "datum", "text": "A", "status": "lost", "record": {} },
                { "id": 8, "kind": "dimension", "text": "20", "status": "ok" },
            ] }),
            &json!({ "markups": [{
                "id": 1, "note": "Thicker", "status": "resolved",
                "anchor": { "at": [1., 2., 3.] }, "found": { "state": "gone" },
            }] }),
        );
        let kinds: Vec<_> = remarks
            .iter()
            .map(|remark| (remark.kind, remark.id))
            .collect();
        let done = Kind::Mark { is_open: false };
        assert_eq!(kinds, [(Kind::Note, 4), (Kind::Datum, 6), (done, 1)]);
        assert_eq!(remarks[0].at, Some([0., 0., 5.]));
        assert!(remarks[1].trouble.is_some() && remarks[1].at.is_none());
        assert_eq!(remarks[2].at, Some([1., 2., 3.]));
        assert!(read(&Value::Null, &Value::Null, &Value::Null).is_empty());
    }
}
