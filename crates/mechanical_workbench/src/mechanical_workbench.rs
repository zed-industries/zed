//! The Mechanical CAD workbench: parts, built up in steps by an engine.

mod components;
mod drawing;
mod handles;
mod item_menu;
mod joints;
mod layout;
mod operation_form;
mod operations;
mod part;
mod part_canvas;
#[cfg(target_os = "macos")]
mod part_renderer;
mod picking;
mod section;
mod sheet;
mod sheet_view;
mod signature;
mod step_inspector;

use engineering_engine::solidcraft::SolidCraft;
use futures::FutureExt as _;
use gpui::{App, actions};

pub use operations::RunTool;
pub use part_canvas::PartCanvas;
pub use sheet_view::{SheetTool, UseSheetTool};

actions!(
    mechanical_workbench,
    [
        /// Creates an empty part.
        NewDesign,
    ]
);

pub fn init(cx: &mut App) {
    engineering_workbench::register::<PartCanvas, NewDesign>(
        |chosen, executor| {
            async move {
                let file = chosen.with_extension("sc");
                let engine = SolidCraft::locate(file.clone());
                engine.create_design(&executor).await?;
                Ok(vec![file])
            }
            .boxed()
        },
        cx,
    );
}
