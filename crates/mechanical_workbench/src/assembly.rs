//! Puts two files together that a person drags onto each other.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use engineering_engine::solidcraft::{create_assembly, free_name, insertion, is_step};
use engineering_workbench::{open_files, require_trust};
use gpui::{Entity, PromptLevel, Task, WeakEntity, Window};
use project::{Project, ProjectPath};
use ui::prelude::*;
use workspace::{
    Toast, WorkbenchKind, Workspace,
    notifications::{DetachAndPromptErr as _, NotificationId},
};

use crate::{PartCanvas, components::notice_for};

struct BuildingAssembly;

fn shown_name(file: &Path) -> String {
    let name = file.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

fn is_board(file: &Path) -> bool {
    file.extension()
        .is_some_and(|extension| extension == "kicad_pcb")
}

/// Where a new assembly with a part goes.
fn assembly_beside(part: &Path) -> PathBuf {
    let name = part.file_stem().unwrap_or_default().to_string_lossy();
    free_name(&part.with_file_name(format!("{name}-assembly.sc")))
}

fn explanation(files: [&Path; 2]) -> String {
    let mut text = String::from("A new assembly is a file of its own. It stays linked to both.");
    if files.into_iter().any(is_step) {
        text = "A new assembly is a file of its own. It holds a copy of the STEP file, and stays \
                linked to other files."
            .into();
    }
    if files.into_iter().any(is_board) {
        text.push_str(" A board with many parts can take a minute.");
    }
    text
}

/// Builds the assembly and opens it. Returns what a person should know.
fn assemble(
    workspace: WeakEntity<Workspace>,
    parts: [PathBuf; 2],
    project_folder: PathBuf,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<Option<String>>> {
    let file = assembly_beside(&parts[0]);
    let executor = cx.background_executor().clone();
    let shown = workspace.update(cx, |workspace, cx| {
        let text = format!(
            "Building {} from {} and {}…",
            shown_name(&file),
            shown_name(&parts[0]),
            shown_name(&parts[1])
        );
        workspace.show_toast(
            Toast::new(NotificationId::unique::<BuildingAssembly>(), text),
            cx,
        );
    });
    if let Err(error) = shown {
        return Task::ready(Err(error));
    }
    let built = cx.background_spawn({
        let file = file.clone();
        async move {
            let [first, second] = &parts;
            create_assembly([first, second], &file, &project_folder, &executor).await
        }
    });
    window.spawn(cx, async move |cx| {
        let built = built.await;
        workspace.update(cx, |workspace, cx| {
            workspace.dismiss_toast(&NotificationId::unique::<BuildingAssembly>(), cx)
        })?;
        let warning = built?;
        open_files(&workspace, WorkbenchKind::MechanicalCad, vec![file], cx).await?;
        Ok(warning)
    })
}

/// Offers to start an assembly from two files of the project panel.
pub fn combine(
    project: &Entity<Project>,
    dropped: &ProjectPath,
    target: &ProjectPath,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let absolute = |path| project.read(cx).absolute_path(path, cx);
    let (Some(dropped_file), Some(target_file)) = (absolute(dropped), absolute(target)) else {
        return false;
    };
    let fits = |file: &Path| insertion(file).is_some();
    // Two boards have no solid between them that a person could mean.
    if !fits(&dropped_file)
        || !fits(&target_file)
        || (is_board(&dropped_file) && is_board(&target_file))
    {
        return false;
    }
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return false;
    };
    let folder = project
        .read(cx)
        .worktree_for_id(target.worktree_id, cx)
        .map(|worktree| worktree.read(cx).abs_path().to_path_buf());
    let answer = window.prompt(
        PromptLevel::Info,
        &format!(
            "Start an assembly with {} and {}?",
            shown_name(&target_file),
            shown_name(&dropped_file)
        ),
        Some(&explanation([&target_file, &dropped_file])),
        &["New Assembly", "Cancel"],
        cx,
    );
    let (project, worktree) = (project.clone(), target.worktree_id);
    let workspace = workspace.downgrade();
    let built = window.spawn(cx, async move |cx| {
        if answer.await != Ok(0) {
            return Ok(());
        }
        let assembled = cx.update(|window, cx| {
            require_trust(&project, worktree, WorkbenchKind::MechanicalCad, cx)?;
            let folder = folder.context("the project has no folder")?;
            let parts = [target_file, dropped_file];
            anyhow::Ok(assemble(workspace.clone(), parts, folder, window, cx))
        })??;
        if let Some(warning) = assembled.await? {
            workspace.update(cx, |workspace, cx| {
                let id = NotificationId::unique::<BuildingAssembly>();
                workspace.show_toast(Toast::new(id, warning), cx);
            })?;
        }
        Ok(())
    });
    built.detach_and_prompt_err("Could not start the assembly", window, cx, |_, _, _| None);
    true
}

impl PartCanvas {
    /// Asks what to do with a file that a person dropped on the open part.
    pub(crate) fn offer_file(
        &mut self,
        file: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((command, parameters)) = insertion(&file) else {
            return false;
        };
        let (own, is_ready) = {
            let design = self.design.read(cx);
            (design.abs_path().to_path_buf(), design.is_ready(cx))
        };
        if own == file || !is_ready || self.is_on_sheet() {
            return false;
        }
        let (own_name, name) = (shown_name(&own), shown_name(&file));
        let answers = [
            "New Assembly".to_owned(),
            format!("Insert into {own_name}"),
            format!("Open {name}"),
            "Cancel".to_owned(),
        ];
        let answers = answers.each_ref().map(|answer| answer.as_str());
        let answer = window.prompt(
            PromptLevel::Info,
            &format!("Put {own_name} and {name} together?"),
            Some(&explanation([&own, &file])),
            &answers,
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let Ok(answer) = answer.await else {
                return;
            };
            let done = this.update_in(cx, |this, window, cx| match answer {
                0 => this.start_assembly(own, file, window, cx),
                1 => this.insert_file(command, parameters, &name, cx),
                2 => {
                    let kind = if is_board(&file) {
                        WorkbenchKind::ElectricalCad
                    } else {
                        WorkbenchKind::MechanicalCad
                    };
                    this.open_linked(kind, file, window, cx);
                }
                _ => {}
            });
            if let Err(error) = done {
                log::debug!("the design closed before the answer: {error}");
            }
        })
        .detach();
        true
    }

    fn start_assembly(
        &mut self,
        own: PathBuf,
        file: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.design.read(cx).is_dirty(cx) {
            let notice = format!(
                "Save {} first. The assembly is built from the saved file.",
                shown_name(&own)
            );
            self.design
                .update(cx, |design, cx| design.show_notice(notice, cx));
            return;
        }
        let (Some(workspace), Some(folder)) =
            (Workspace::for_window(window, cx), self.project_folder(cx))
        else {
            return;
        };
        let built = assemble(workspace.downgrade(), [own, file], folder, window, cx);
        cx.spawn(async move |this, cx| {
            let built = built.await;
            let shown = this.update(cx, |this, cx| {
                this.design.update(cx, |design, cx| match built {
                    Ok(Some(warning)) => design.show_notice(warning, cx),
                    Ok(None) => {}
                    Err(error) => design.show_error(&error, cx),
                })
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its assembly was built: {error}");
            }
        })
        .detach();
    }

    fn insert_file(
        &mut self,
        command: &'static str,
        parameters: serde_json::Value,
        name: &str,
        cx: &mut Context<Self>,
    ) {
        let reading = format!("Reading {name}. A board with many parts can take a minute.");
        let changed = self.design.update(cx, |design, cx| {
            let changed = design.change(command, parameters, cx);
            // A refusal has its own notice already.
            if design.notice_text().is_none() {
                design.show_notice(reading, cx);
            }
            changed
        });
        let done = format!("Inserted {name}. Right-click it to move, turn or fix it.");
        cx.spawn(async move |this, cx| {
            let Some(reply) = changed.await else {
                return;
            };
            let notice = notice_for(command, &reply).unwrap_or(done);
            let shown = this.update(cx, |this, cx| {
                this.design
                    .update(cx, |design, cx| design.show_notice(notice, cx))
            });
            if let Err(error) = shown {
                log::debug!("the design closed before {command} ended: {error}");
            }
        })
        .detach();
    }

    fn project_folder(&self, cx: &App) -> Option<PathBuf> {
        let design = self.design.read(cx);
        let project = design.project().read(cx);
        let worktree = project.worktree_for_id(design.project_path().worktree_id, cx)?;
        Some(worktree.read(cx).abs_path().to_path_buf())
    }
}
