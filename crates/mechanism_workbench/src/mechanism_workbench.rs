//! The Mechanism Simulation workbench: linkages that move while a person
//! draws them.

mod apply;
mod frame;
mod labels;
mod mechanism_canvas;
mod motion_graph;
mod panel;
mod solid;

use engineering_engine::simulator::MECHANISMS;
use futures::FutureExt as _;
use gpui::{App, actions};

pub use mechanism_canvas::MechanismCanvas;

actions!(
    mechanism_workbench,
    [
        /// Creates an empty mechanism.
        NewDesign,
    ]
);

pub fn init(cx: &mut App) {
    engineering_workbench::register::<MechanismCanvas, NewDesign>(
        |chosen, _| {
            async move {
                let file = chosen.with_extension("mechanism");
                MECHANISMS.create_design(&file)?;
                Ok(vec![file])
            }
            .boxed()
        },
        cx,
    );
}
