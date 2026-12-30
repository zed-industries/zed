//! What a person wants to see of a part, for every part alike.

use db::kvp::KeyValueStore;
use engineering_workbench::{MenuChoice, Tool};
use gpui::Global;
use ui::prelude::*;
use util::ResultExt as _;

use crate::{
    PartCanvas,
    part::{BoardLayer, Body},
    part_renderer::Shading,
};

const SETTING: &str = "part_view_hidden";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Layer {
    /// The lines around the faces of a solid.
    Outlines,
    /// The same around copper and lettering, which are so many that they hide
    /// the board.
    BoardOutlines,
    Copper,
    Lettering,
    /// Notes, tolerances, and the marks of a review.
    Remarks,
    /// Images and scans to model from.
    Pictures,
}

impl Layer {
    const ALL: [Self; 6] = [
        Self::Remarks,
        Self::Pictures,
        Self::Outlines,
        Self::BoardOutlines,
        Self::Copper,
        Self::Lettering,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Outlines => "outlines",
            Self::BoardOutlines => "board-outlines",
            Self::Copper => "copper",
            Self::Lettering => "lettering",
            Self::Remarks => "remarks",
            Self::Pictures => "pictures",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Outlines => "Outlines",
            Self::BoardOutlines => "Outlines of Copper and Lettering",
            Self::Copper => "Copper",
            Self::Lettering => "Lettering",
            Self::Remarks => "Notes and Tolerances",
            Self::Pictures => "Images and Scans",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ViewOptions {
    hidden: Vec<Layer>,
}

impl Default for ViewOptions {
    fn default() -> Self {
        Self {
            hidden: vec![Layer::BoardOutlines],
        }
    }
}

impl Global for ViewOptions {}

impl ViewOptions {
    pub fn register(cx: &mut App) {
        let saved = KeyValueStore::global(cx).read_kvp(SETTING).log_err();
        if let Some(saved) = saved.flatten() {
            cx.set_global(Self::read(&saved));
        }
    }

    fn read(saved: &str) -> Self {
        let is_hidden = |layer: &Layer| saved.split(',').any(|key| key == layer.key());
        Self {
            hidden: Layer::ALL.into_iter().filter(is_hidden).collect(),
        }
    }

    fn write(&self) -> String {
        let keys: Vec<_> = self.hidden.iter().map(|layer| layer.key()).collect();
        keys.join(",")
    }

    pub fn of(cx: &App) -> Self {
        cx.try_global::<Self>().cloned().unwrap_or_default()
    }

    pub fn shows(&self, layer: Layer) -> bool {
        !self.hidden.contains(&layer)
    }

    pub fn hides(&self, body: &Body) -> bool {
        match body.layer() {
            Some(BoardLayer::Copper) => !self.shows(Layer::Copper),
            Some(BoardLayer::Lettering) => !self.shows(Layer::Lettering),
            None => false,
        }
    }

    pub fn shows_outline(&self, body: &Body) -> bool {
        self.shows(match body.layer() {
            Some(_) => Layer::BoardOutlines,
            None => Layer::Outlines,
        })
    }

    pub fn toggle(layer: Layer, cx: &mut App) {
        let mut options = Self::of(cx);
        if options.shows(layer) {
            options.hidden.push(layer);
        } else {
            options.hidden.retain(|hidden| *hidden != layer);
        }
        let text = options.write();
        cx.set_global(options);
        let store = KeyValueStore::global(cx);
        db::write_and_log(cx, move || async move {
            store.write_kvp(SETTING.into(), text).await
        });
    }
}

impl PartCanvas {
    pub(crate) fn layer_choices(&self, cx: &App) -> Vec<MenuChoice> {
        let options = ViewOptions::of(cx);
        let bodies = self.part.iter().flat_map(|part| &part.bodies);
        let mut layers = bodies.filter_map(Body::layer);
        let has_board = layers.next().is_some();
        Layer::ALL
            .into_iter()
            .filter(|layer| {
                let is_of_board =
                    !matches!(layer, Layer::Outlines | Layer::Remarks | Layer::Pictures);
                has_board || !is_of_board
            })
            .map(|layer| {
                MenuChoice::new(layer.title(), move |_, cx| ViewOptions::toggle(layer, cx))
                    .on(options.shows(layer))
            })
            .collect()
    }

    pub(crate) fn view_menu(&self, cx: &Context<Self>) -> Tool {
        let shadings = [
            ("A Color for Each Body", Shading::Bodies),
            ("Draft for Molding", Shading::Draft),
            ("Zebra Stripes", Shading::Zebra),
            ("Curvature", Shading::Curvature),
            ("Reflections", Shading::Surroundings),
        ];
        let shadings = shadings.map(|(title, shading)| {
            let choice = self.choice(title, cx, move |this, _, cx| this.shade(shading, cx));
            choice.on(self.shading == shading)
        });
        let mut choices = self.layer_choices(cx);
        choices.extend(shadings);
        if !self.is_sculpting() {
            choices.push(self.render_choice(cx));
        }
        Tool::Menu {
            id: "View",
            label: "View".into(),
            choices,
        }
    }

    /// Colours the part, or stops when it is coloured like this already.
    pub(crate) fn shade(&mut self, shading: Shading, cx: &mut Context<Self>) {
        let is_on = self.shading == shading;
        self.shading = if is_on { Shading::Plain } else { shading };
        cx.notify();
    }

    pub(crate) fn shading_hint(&self) -> Option<&'static str> {
        Some(match self.shading {
            Shading::Plain | Shading::Bodies => return None,
            Shading::Draft => {
                "Green leaves a mold upwards, blue downwards. Red slopes less than 1° and sticks."
            }
            Shading::Curvature => {
                "Blue is flat. Red bends as tightly as a tenth of the part's size, or more."
            }
            Shading::Surroundings => "A reflection that jumps shows where it is not smooth.",
            Shading::Zebra => "Stripes that break or bend sharply show where it is not smooth.",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_choices_are_remembered() {
        let options = ViewOptions::default();
        assert!(options.shows(Layer::Outlines) && !options.shows(Layer::BoardOutlines));
        assert_eq!(ViewOptions::read(&options.write()), options);
        let hidden = vec![Layer::Outlines, Layer::Copper];
        let options = ViewOptions { hidden };
        assert_eq!(ViewOptions::read(&options.write()), options);
        assert!(ViewOptions::read("").shows(Layer::BoardOutlines));
    }
}
