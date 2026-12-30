//! What the engine shows of a study at one moment.

use std::rc::Rc;

use engineering_workbench::{Chart, LiveFrame, Part, Scope, ValueSlider};
use serde::Deserialize;
use ui::SharedString;

use crate::{space::Space, tunnel::Flow};

#[derive(Debug, Deserialize)]
pub struct StudyFrame {
    revision: u64,
    is_running: bool,
    pub can_run: bool,
    pub sections: Vec<Part>,
    pub charts: Vec<Chart>,
    /// All charts that the study has, whether they are shown or not.
    pub plots: Vec<Plot>,
    /// Names of sets of charts that belong together.
    pub layouts: Vec<SharedString>,
    pub warnings: Vec<SharedString>,
    sliders: Vec<ValueSlider>,
    pub picture: Picture,
}

/// What only one kind of study has.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Picture {
    Exports {
        exports: Vec<Format>,
        /// What a controller can be extended with: the names that the engine
        /// and a person use.
        blocks: Vec<(SharedString, SharedString)>,
    },
    Flow(Flow),
    Space {
        space: Box<Space>,
    },
    /// Why there is no tunnel with three dimensions.
    Problem {
        problem: SharedString,
    },
    /// A study that has only values and charts.
    Nothing,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Plot {
    pub id: SharedString,
    pub name: SharedString,
    pub is_shown: bool,
}

/// Something that a controller can be built from.
#[derive(Clone, Debug, Deserialize)]
pub struct Format {
    pub id: SharedString,
    pub name: SharedString,
    /// Why it cannot be built from this.
    pub problem: Option<SharedString>,
}

impl StudyFrame {
    pub fn formats(&self) -> &[Format] {
        match &self.picture {
            Picture::Exports { exports, .. } => exports,
            _ => &[],
        }
    }

    pub fn blocks(&self) -> &[(SharedString, SharedString)] {
        match &self.picture {
            Picture::Exports { blocks, .. } => blocks,
            _ => &[],
        }
    }

    pub fn flow(&self) -> Option<&Flow> {
        match &self.picture {
            Picture::Flow(flow) => Some(flow),
            _ => None,
        }
    }

    /// A frame with nothing but a tunnel.
    #[cfg(test)]
    pub fn showing(space: Space) -> Self {
        Self {
            revision: 0,
            is_running: true,
            can_run: true,
            sections: Vec::new(),
            charts: Vec::new(),
            plots: Vec::new(),
            layouts: Vec::new(),
            warnings: Vec::new(),
            sliders: Vec::new(),
            picture: Picture::Space {
                space: Box::new(space),
            },
        }
    }

    pub fn space(&self) -> Option<&Space> {
        match &self.picture {
            Picture::Space { space } => Some(space),
            _ => None,
        }
    }

    pub fn space_problem(&self) -> Option<&SharedString> {
        match &self.picture {
            Picture::Problem { problem } => Some(problem),
            _ => None,
        }
    }

    /// The charts, to draw them without this frame.
    pub fn shared_charts(&self) -> Vec<Rc<Chart>> {
        self.charts.iter().cloned().map(Rc::new).collect()
    }
}

impl LiveFrame for StudyFrame {
    fn revision(&self) -> u64 {
        self.revision
    }

    fn is_running(&self) -> bool {
        self.is_running
    }

    fn part(&self) -> Option<&Part> {
        None
    }

    fn part_at(&self, index: usize) -> Option<&Part> {
        self.sections.iter().find(|section| section.index == index)
    }

    fn scopes(&self) -> &[Scope] {
        &[]
    }

    fn sliders(&self) -> &[ValueSlider] {
        &self.sliders
    }
}
