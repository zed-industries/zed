use gpui::{App, Entity, WeakEntity, Window};
use project::git_store::{Repository, UnshallowState};
use std::rc::Rc;
use ui::{Tooltip, prelude::*};
use workspace::Workspace;

#[derive(IntoElement)]
pub(crate) struct ShallowBoundaryNotice {
    pub repository: Entity<Repository>,
    pub workspace: WeakEntity<Workspace>,
    pub single_file: bool,
    pub on_load: Rc<dyn Fn(bool, &mut Window, &mut App)>,
}

impl RenderOnce for ShallowBoundaryNotice {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            repository,
            workspace,
            single_file,
            on_load,
        } = self;
        let unshallow_state = repository.read(cx).unshallow_state();
        let can_fetch = workspace
            .upgrade()
            .is_some_and(|workspace| !workspace.read(cx).project().read(cx).is_via_collab());
        let fetch_in_flight = unshallow_state == UnshallowState::InProgress;
        let (fetch_label, fetch_tooltip) = match unshallow_state {
            UnshallowState::Idle => (
                "Fetch Missing History",
                "Run `git fetch --unshallow` to download the full history, then show this commit's changes.",
            ),
            UnshallowState::InProgress => ("Fetching…", "Fetching the missing history"),
            UnshallowState::Unshallowed => (
                "Reload Changes",
                "Show this commit's changes using the downloaded history",
            ),
        };
        let (snapshot_label, snapshot_tooltip) = if single_file {
            (
                "Load File Snapshot",
                "Show this file's full contents at this commit as added.",
            )
        } else {
            (
                "Load Full Snapshot",
                "Show every file at this commit as added. This can be slow in large repositories.",
            )
        };
        v_flex()
            .flex_grow(1.)
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                Label::new("This commit is at the boundary of a shallow clone.")
                    .color(Color::Muted),
            )
            .child(
                Label::new(
                    "Its parent history was not fetched, so the changes it introduced cannot be shown.",
                )
                .color(Color::Muted),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(can_fetch, |this| {
                        let on_load = on_load.clone();
                        this.child(
                            Button::new("fetch-unshallow", fetch_label)
                                .style(ButtonStyle::Filled)
                                .disabled(fetch_in_flight)
                                .tooltip(Tooltip::text(fetch_tooltip))
                                .on_click(move |_, window, cx| {
                                    if repository.read(cx).unshallow_state() == UnshallowState::InProgress {
                                        return;
                                    }
                                    let fetch = crate::commit_tooltip::fetch_unshallow(
                                        repository.clone(),
                                        workspace.clone(),
                                        window,
                                        cx,
                                    );
                                    let on_load = on_load.clone();
                                    window
                                        .spawn(cx, async move |cx| {
                                            fetch.await?;
                                            cx.update(|window, cx| on_load(false, window, cx))
                                        })
                                        .detach_and_log_err(cx);
                                }),
                        )
                    })
                    .child(
                        Button::new("load-shallow-snapshot", snapshot_label)
                            .style(ButtonStyle::Outlined)
                            .disabled(unshallow_state != UnshallowState::Idle)
                            .tooltip(Tooltip::text(snapshot_tooltip))
                            .on_click(move |_, window, cx| on_load(true, window, cx)),
                    ),
            )
    }
}
