//! The Electrical CAD workbench: schematics and boards, edited by an engine.

#[cfg(target_os = "macos")]
mod canvas;
#[cfg(target_os = "macos")]
mod canvas_renderer;
mod design_view;
mod drawing;
mod inspector;
mod persistence;
mod viewport;

use gpui::{App, AppContext as _};
use workspace::{WorkbenchKind, register_serializable_item, register_workbench};

pub use design_view::DesignView;

pub fn init(cx: &mut App) {
    register_serializable_item::<DesignView>(cx);
    register_workbench(
        WorkbenchKind::ElectricalCad,
        |project, abs_path, project_path, cx| {
            Box::new(cx.new(|cx| DesignView::new(project, abs_path, project_path, cx)))
        },
        cx,
    );
}
