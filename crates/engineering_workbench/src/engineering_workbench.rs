//! What the workbenches of all engineering tools share: the open file with its
//! engine session, the tab around the canvas, and the controls that work the
//! same for every engine. Nothing here names an engine or a discipline.

mod apply;
mod bill_of_materials;
pub mod camera;
mod chart;
#[cfg(target_os = "macos")]
pub mod depth_canvas;
mod design;
mod field_editor;
mod file_chooser;
mod live;
mod materials;
#[cfg(target_os = "macos")]
pub mod native_canvas;
mod persistence;
mod project_bill;
mod scope;
mod search_picker;
mod side_panel;
mod slider;
mod toolbar;
mod view_cube;
mod viewport;
mod workbench_view;

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use futures::future::BoxFuture;
use gpui::{
    Action, App, AppContext as _, AsyncWindowContext, BackgroundExecutor, Context, WeakEntity,
    Window,
};
use project::ProjectPath;
use workspace::{
    Workbench, WorkbenchKind, Workspace, notifications::DetachAndPromptErr as _,
    register_serializable_item, register_workbench,
};

pub use apply::{Applied, applied_line};
pub use bill_of_materials::{BILL_FOLDER, BillLine, BillOfMaterials, render_bill};
pub use chart::{
    Axis, Chart, ChartCursor, ChartEvent, ChartHandle, ChartHold, ChartLine, ChartMark, Shape,
    Tone, render_chart,
};
pub use design::{Design, DesignEvent, Discipline, require_trust};
pub use field_editor::{FieldEditor, editable_value};
pub use file_chooser::choose_file;
pub use live::{Live, LiveCanvas, LiveFrame, Part, PartValue, ValueKind, ValueSlider, readings};
pub use materials::{
    MaterialLibrary, Materials, NewMaterial, OpenMaterialLibrary, open_material_library,
};
pub use project_bill::{BillSource, BuiltDesign, ProjectBill, open_project_bill};
pub use scope::{Plot, Scope, render_scopes};
pub use search_picker::{SearchChoice, SearchPicker, search_picker};
pub use side_panel::PanelButton;
pub use slider::{SliderMove, slider};
pub use toolbar::{MenuChoice, PlacedMenu, Tool, ToolButton};
pub use view_cube::{ViewCube, render_view_cube};
pub use viewport::{Extent, Viewport, grid_step, middle};
pub use workbench_view::{
    CheckDesign, Redo, StepHistoryBack, StepHistoryForward, TogglePanel, TogglePlayback, Undo,
    WorkbenchCanvas, WorkbenchView, ZoomIn, ZoomOut, ZoomToFit, canvas_error,
};

/// Adds what does not belong to one workbench.
pub fn init(cx: &mut App) {
    materials::init(cx);
}

/// Creates the files of a new design at a path without an extension, and
/// returns those to open. The last one is shown.
pub type CreateDesign = fn(PathBuf, BackgroundExecutor) -> BoxFuture<'static, Result<Vec<PathBuf>>>;

/// Adds a workbench to the workspace. The action `A` starts a new design.
pub fn register<C: WorkbenchCanvas, A: Action + Default>(create: CreateDesign, cx: &mut App) {
    register_serializable_item::<WorkbenchView<C>>(cx);
    side_panel::SidePanel::register::<C>(cx);
    register_workbench(
        C::DISCIPLINE.kind,
        Workbench {
            open: |project, abs_path, project_path, cx| {
                Box::new(cx.new(|cx| WorkbenchView::<C>::new(project, abs_path, project_path, cx)))
            },
            new_document: Some(("New Design…", || Box::new(A::default()))),
            combine: C::COMBINE,
        },
        cx,
    );
    cx.observe_new(move |workspace: &mut Workspace, _, _| {
        workspace.register_action(move |workspace, _: &A, window, cx| {
            new_design(workspace, C::DISCIPLINE.kind, create, window, cx);
        });
    })
    .detach();
}

fn new_design(
    workspace: &mut Workspace,
    kind: WorkbenchKind,
    create: CreateDesign,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let folder = project
        .read(cx)
        .visible_worktrees(cx)
        .next()
        .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
        .unwrap_or_else(|| paths::home_dir().clone());
    let chosen = cx.prompt_for_new_path(&folder, Some("untitled"));
    cx.spawn_in(window, async move |workspace, cx| {
        let Some(chosen) = chosen.await?? else {
            return Ok(());
        };
        let files = cx
            .background_spawn(create(chosen, cx.background_executor().clone()))
            .await?;
        open_files(&workspace, kind, files, cx).await
    })
    .detach_and_prompt_err("Could not create the design", window, cx, |_, _, _| None);
}

/// Opens files in a tab of a workbench, and shows the last one.
pub async fn open_files(
    workspace: &WeakEntity<Workspace>,
    kind: WorkbenchKind,
    files: Vec<PathBuf>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
    for file in files {
        let folder = file.parent().context("the new design has no folder")?;
        let (worktree, folder) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(folder, true, cx)
            })
            .await?;
        let path = ProjectPath {
            worktree_id: worktree.read_with(cx, |worktree, _| worktree.id()),
            path: folder
                .join(util::rel_path::RelPath::from_unix_str(file_name(&file)?)?)
                .into(),
        };
        let opened = workspace.update_in(cx, |workspace, window, cx| {
            if workspace.active_workbench(cx) != kind {
                let pane = workspace.active_pane().clone();
                workspace.open_workbench_tab(&pane, window, cx);
                let pane = workspace.active_pane().clone();
                workspace.choose_workbench(&pane, kind, window, cx);
            }
            workspace.open_path(path, None, true, window, cx)
        })?;
        opened.await?;
    }
    Ok(())
}

fn file_name(file: &Path) -> Result<&str> {
    let name = file.file_name().and_then(|name| name.to_str());
    name.context("the name of the design is not valid text")
}
