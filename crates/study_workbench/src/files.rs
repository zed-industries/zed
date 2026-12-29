//! Files that a study reads and writes besides its own: aerofoils, designs to
//! compare with, and tables of its plots.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use engineering_workbench::{Applied as _, LiveCanvas as _};
use gpui::PathPromptOptions;
use serde::Deserialize;
use serde_json::json;
use ui::prelude::*;

use crate::{Study, StudyCanvas};

/// No file of an aerofoil or a design is nearly as long.
const LONGEST_FILE: u64 = 4_000_000;

#[derive(Deserialize)]
struct Table {
    text: String,
}

fn read_text(path: &Path) -> Result<String> {
    let length = std::fs::metadata(path)?.len();
    ensure!(
        length <= LONGEST_FILE,
        "{} is too long to be such a file.",
        path.display()
    );
    std::fs::read_to_string(path).with_context(|| format!("could not read {}", path.display()))
}

impl<S: Study> StudyCanvas<S> {
    /// Lets a person choose a file, and sends its name and text to the engine.
    pub(crate) fn choose_file(&mut self, command: &'static str, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let path = async { anyhow::Ok(chosen.await??.and_then(|mut paths| paths.pop())) };
            let sent = match path.await {
                Ok(Some(path)) => {
                    let sent = this.update(cx, |this, cx| this.send_file(command, path, cx));
                    match sent {
                        Ok(sent) => sent.await,
                        Err(error) => Err(error),
                    }
                }
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = sent {
                let shown = this.update(cx, |this, cx| this.show_problem(&error, cx));
                if let Err(closed) = shown {
                    log::debug!("the study closed before {error:#}: {closed}");
                }
            }
        })
        .detach();
    }

    pub(crate) fn send_file(
        &mut self,
        command: &'static str,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> gpui::Task<Result<()>> {
        let name = path.file_stem().unwrap_or_default();
        let name = name.to_string_lossy().into_owned();
        let text = cx.background_spawn(async move { read_text(&path) });
        cx.spawn(async move |this, cx| {
            let text = text.await?;
            this.update(cx, |this, cx| {
                this.change(command, json!({ "name": name, "text": text }), cx)
            })
        })
    }

    /// Asks where to save the table of a plot, and writes it there.
    pub(crate) fn choose_table(&mut self, id: SharedString, cx: &mut Context<Self>) {
        let source = self.live().design.read(cx).abs_path().clone();
        let folder = source.parent().unwrap_or(Path::new("/"));
        let name = source.file_stem().unwrap_or_default().to_string_lossy();
        let chosen = cx.prompt_for_new_path(folder, Some(&format!("{name}-{id}.csv")));
        cx.spawn(async move |this, cx| {
            let path = async { anyhow::Ok(chosen.await??) };
            let written = match path.await {
                Ok(Some(path)) => {
                    let written = this.update(cx, |this, cx| this.write_table(id, path, cx));
                    match written {
                        Ok(written) => written.await,
                        Err(error) => Err(error),
                    }
                }
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = written {
                let shown = this.update(cx, |this, cx| this.show_problem(&error, cx));
                if let Err(closed) = shown {
                    log::debug!("the study closed before {error:#}: {closed}");
                }
            }
        })
        .detach();
    }

    pub(crate) fn write_table(
        &mut self,
        id: SharedString,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> gpui::Task<Result<()>> {
        let table = self.session(cx).map(|session| {
            session.update(cx, |session, cx| {
                session.query_as::<Table>("table", json!({ "id": id }), cx)
            })
        });
        cx.background_spawn(async move {
            let table = table.context("The engine is not running.")?.await?;
            std::fs::write(&path, table.text)
                .with_context(|| format!("could not write {}", path.display()))
        })
    }
}
