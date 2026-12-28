//! The Electrical CAD workbench: schematics and boards, edited by an engine.

#[cfg(target_os = "macos")]
mod canvas;
#[cfg(target_os = "macos")]
mod canvas_renderer;
mod design_canvas;
mod drawing;
mod inspector;
mod viewport;

use engineering_engine::kelvin::Kelvin;
use futures::FutureExt as _;
use gpui::{App, actions};

pub use design_canvas::DesignCanvas;

actions!(
    electrical_workbench,
    [
        /// Creates a project with an empty schematic and an empty board.
        NewDesign,
    ]
);

pub fn init(cx: &mut App) {
    engineering_workbench::register::<DesignCanvas, NewDesign>(
        |chosen, executor| {
            async move {
                let project = Kelvin::locate().create_project(&chosen, &executor).await?;
                // A design starts in its schematic, so that is shown.
                let files = ["kicad_pcb", "kicad_sch"].map(|kind| project.with_extension(kind));
                Ok(files.to_vec())
            }
            .boxed()
        },
        cx,
    );
}
