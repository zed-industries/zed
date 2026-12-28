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

use anyhow::Context as _;
use engineering_engine::kelvin::Kelvin;
use gpui::{App, AppContext as _, Context, Window, actions};
use project::ProjectPath;
use workspace::{
    Workbench, WorkbenchKind, Workspace, notifications::DetachAndPromptErr as _,
    register_serializable_item, register_workbench,
};

pub use design_view::DesignView;

actions!(
    electrical_workbench,
    [
        /// Creates a project with an empty schematic and an empty board.
        NewDesign,
    ]
);

pub fn init(cx: &mut App) {
    register_serializable_item::<DesignView>(cx);
    register_workbench(
        WorkbenchKind::ElectricalCad,
        Workbench {
            open: |project, abs_path, project_path, cx| {
                Box::new(cx.new(|cx| DesignView::new(project, abs_path, project_path, cx)))
            },
            new_document: Some(("New Design…", || Box::new(NewDesign))),
        },
        cx,
    );
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(new_design);
    })
    .detach();
}

fn new_design(
    workspace: &mut Workspace,
    _: &NewDesign,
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
        let executor = cx.background_executor().clone();
        let created = cx
            .background_spawn(
                async move { Kelvin::locate().create_project(&chosen, &executor).await },
            )
            .await?;
        let folder = created.parent().context("the new project has no folder")?;
        let (worktree, folder) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(folder, true, cx)
            })
            .await?;
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        // The schematic opens last, because a design starts there.
        for extension in ["kicad_pcb", "kicad_sch"] {
            let file = created.with_extension(extension);
            let name = file.file_name().and_then(|name| name.to_str());
            let name = name.context("the name of the project is not valid text")?;
            let path = ProjectPath {
                worktree_id,
                path: folder
                    .join(util::rel_path::RelPath::from_unix_str(name)?)
                    .into(),
            };
            let opened = workspace.update_in(cx, |workspace, window, cx| {
                if workspace.active_workbench(cx) != WorkbenchKind::ElectricalCad {
                    let pane = workspace.active_pane().clone();
                    workspace.open_workbench_tab(&pane, window, cx);
                    let pane = workspace.active_pane().clone();
                    workspace.choose_workbench(&pane, WorkbenchKind::ElectricalCad, window, cx);
                }
                workspace.open_path(path, None, true, window, cx)
            })?;
            opened.await?;
        }
        anyhow::Ok(())
    })
    .detach_and_prompt_err("Could not create the design", window, cx, |_, _, _| None);
}
