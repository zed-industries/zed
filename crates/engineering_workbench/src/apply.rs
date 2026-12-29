//! Turns a design of one discipline into a new design of another: a card that
//! shows what will be created, and the steps after a person accepts it.

use std::path::{Path, PathBuf};

use anyhow::{Error, Result};
use gpui::{Entity, Task, Window};
use ui::prelude::*;
use workspace::{WorkbenchKind, Workspace};

use crate::{Design, open_files};

/// Something that a design becomes when it is applied.
pub trait Applied: Render + Sized {
    const TITLE: &'static str;
    /// Tells what is created, and what stays as it is.
    const NOTE: &'static str;
    /// What the button that creates it says.
    const CREATE: &'static str;

    /// The title, the note, and the button, for a design that can become several
    /// things.
    fn wording(&self) -> [&'static str; 3] {
        [Self::TITLE, Self::NOTE, Self::CREATE]
    }

    /// The workbench that opens what is created.
    fn kind(&self) -> WorkbenchKind;

    fn design(&self) -> &Entity<Design>;

    /// Creates the files at a path without an extension, and returns those to
    /// open. The last one is shown.
    fn create_at(&mut self, path: PathBuf, cx: &mut Context<Self>) -> Task<Result<Vec<PathBuf>>>;

    fn close_preview(&mut self, cx: &mut Context<Self>);

    fn show_problem(&mut self, error: &Error, cx: &mut Context<Self>) {
        let design = self.design().clone();
        design.update(cx, |design, cx| design.show_error(error, cx));
    }

    /// Asks where to create the files, creates them, and opens them.
    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = self.design().read(cx).abs_path().clone();
        let folder = source.parent().unwrap_or(Path::new("/"));
        let name = source.file_stem().unwrap_or_default().to_string_lossy();
        let chosen = cx.prompt_for_new_path(folder, Some(&name));
        let Some(workspace) = Workspace::for_window(window, cx) else {
            return;
        };
        let workspace = workspace.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            let created = async {
                let Some(chosen) = chosen.await?? else {
                    return Ok(None);
                };
                let (kind, creating) = this.update(cx, |this, cx| {
                    let kind = this.kind();
                    (kind, this.create_at(chosen.with_extension(""), cx))
                })?;
                anyhow::Ok(Some((kind, creating.await?)))
            }
            .await;
            let opened = match created {
                Ok(Some((kind, files))) => open_files(&workspace, kind, files, cx).await,
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = opened {
                let shown = this.update(cx, |this, cx| this.show_problem(&error, cx));
                if let Err(closed) = shown {
                    log::debug!("the design closed before {error:#}: {closed}");
                }
            }
        })
        .detach();
    }

    fn render_apply_card(
        &self,
        content: impl IntoElement,
        is_creating: bool,
        can_create: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let [title, note, create] = self.wording();
        let label = if is_creating { "Creating…" } else { create };
        v_flex()
            .w(px(420.))
            .p_3()
            .gap_2()
            .occlude()
            .elevation_3(cx)
            .child(Headline::new(title).size(HeadlineSize::Small))
            .child(Label::new(note).size(LabelSize::Small).color(Color::Muted))
            .child(
                v_flex()
                    .id("apply-preview")
                    .w_full()
                    .max_h(px(360.))
                    .overflow_y_scroll()
                    .child(content),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel-apply", "Cancel")
                            .disabled(is_creating)
                            .on_click(cx.listener(|this, _, _, cx| this.close_preview(cx))),
                    )
                    .child(
                        Button::new("create-applied", label)
                            .style(ButtonStyle::Filled)
                            .disabled(is_creating || !can_create)
                            .on_click(cx.listener(|this, _, window, cx| this.create(window, cx))),
                    ),
            )
            .into_any_element()
    }
}

/// A line of the card: a name, and what becomes of it.
pub fn applied_line(name: SharedString, detail: impl IntoElement) -> Div {
    h_flex()
        .w_full()
        .gap_2()
        .items_start()
        .child(
            div()
                .w_1_3()
                .flex_none()
                .child(Label::new(name).size(LabelSize::Small)),
        )
        .child(div().flex_1().min_w_0().child(detail))
}
