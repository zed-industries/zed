//! The Electronics Simulation workbench: circuits that run while a person
//! draws them.

mod apply;
mod circuit_canvas;
mod frame;
mod panel;
mod schematic;
mod scope_view;

use engineering_engine::circuitjs::CircuitJs;
use futures::FutureExt as _;
use gpui::{App, actions};

pub use circuit_canvas::CircuitCanvas;

actions!(
    circuit_workbench,
    [
        /// Creates an empty circuit.
        NewDesign,
    ]
);

pub fn init(cx: &mut App) {
    engineering_workbench::register::<CircuitCanvas, NewDesign>(
        |chosen, _| {
            async move {
                let file = chosen.with_extension("circuit");
                CircuitJs::create_design(&file)?;
                Ok(vec![file])
            }
            .boxed()
        },
        cx,
    );
}
