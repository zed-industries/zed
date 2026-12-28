use std::{env, ops::Range, path::Path};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use gpui::{BackgroundExecutor, Entity, Focusable, PromptLevel, Subscription, Task, uniform_list};
use project::LocalEditReservation;
use serde::{Deserialize, Serialize};
use ui::ListItem;
use ui::prelude::*;
use ui_input::{ErasedEditorEvent, InputField};
use util::command::new_command;

use super::{DesignKind, KiCadDocument, toolbar_button};

#[derive(Deserialize)]
struct DesignSnapshot {
    revision: String,
    components: Vec<Component>,
}

#[derive(Deserialize)]
struct Component {
    id: String,
    reference: String,
    value: String,
    position: Option<[f64; 2]>,
}

#[derive(Serialize)]
struct Edit {
    revision: String,
    id: String,
    #[serde(flatten)]
    change: Change,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Change {
    Value(String),
    Position([f64; 2]),
}

struct Selection {
    index: usize,
    first_field: Entity<InputField>,
    second_field: Option<Entity<InputField>>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Default)]
pub(super) struct Inspector {
    snapshot: Option<DesignSnapshot>,
    selection: Option<Selection>,
    message: Option<(SharedString, Color)>,
    busy: bool,
    reservation: Option<LocalEditReservation>,
}

impl Inspector {
    pub(super) fn is_busy(&self) -> bool {
        self.busy
    }
}

impl KiCadDocument {
    pub(super) fn show_inspector(&mut self, cx: &mut Context<Self>) {
        self.showing_report = false;
        if self.inspector.is_none() {
            self.inspector = Some(Inspector::default());
            self.load_components(cx);
        }
        cx.notify();
    }

    pub(crate) fn saving(&self) -> bool {
        self.dirty && self.inspector.as_ref().is_some_and(Inspector::is_busy)
    }

    fn load_components(&mut self, cx: &mut Context<Self>) {
        if self.kicad_busy() || self.dirty {
            return;
        }
        let Some(inspector) = self.inspector.as_mut() else {
            return;
        };
        inspector.selection = None;
        inspector.snapshot = None;
        inspector.busy = true;
        inspector.message = Some(("Loading components…".into(), Color::Muted));
        cx.notify();
        self.run_inspector(None, cx).detach_and_log_err(cx);
    }

    fn start_bridge(
        &mut self,
        edit: Option<Edit>,
        cx: &mut Context<Self>,
    ) -> Result<Task<Result<DesignSnapshot>>> {
        let root = self.trusted_root(true, cx)?;
        let inspector = self.inspector.as_mut().context("Inspector closed")?;
        if inspector.reservation.is_none() {
            inspector.reservation = Some(
                self.project
                    .read(cx)
                    .reserve_local_edit(&self.project_path, cx)?,
            );
        }
        let reservation = inspector.reservation.clone();
        let path = self.abs_path.clone();
        let executor = cx.background_executor().clone();
        Ok(cx.background_spawn(async move {
            let _reservation = reservation;
            let path = super::checked_path(&path, &root)?;
            run_bridge(&path, edit, &executor).await
        }))
    }

    fn run_inspector(&mut self, edit: Option<Edit>, cx: &mut Context<Self>) -> Task<Result<()>> {
        let saving = edit.is_some();
        let task = self.start_bridge(edit, cx);
        cx.spawn(async move |this, cx| {
            let result = match task {
                Ok(task) => task.await,
                Err(error) => Err(error),
            };
            this.update(cx, |this, cx| {
                this.set_busy(false, cx);
                let inspector = this.inspector.as_mut().context("Inspector closed")?;
                match result {
                    Ok(snapshot) => {
                        inspector.snapshot = Some(snapshot);
                        inspector.selection = None;
                        inspector.message =
                            saving.then(|| ("Saved and verified in KiCad.".into(), Color::Success));
                        if saving {
                            this.dirty = false;
                            cx.emit(());
                            this.invalidate_outputs(cx);
                            this.refresh_preview(cx);
                        }
                        Ok(())
                    }
                    Err(error) => {
                        if !saving {
                            inspector.reservation = None;
                        } else {
                            this.report = None;
                            this.showing_report = false;
                        }
                        inspector.message = Some((format!("{error:#}").into(), Color::Error));
                        Err(error)
                    }
                }
            })?
        })
    }

    fn set_busy(&mut self, busy: bool, cx: &mut Context<Self>) {
        if let Some(inspector) = &mut self.inspector {
            inspector.busy = busy;
            if let Some(selection) = &inspector.selection {
                for field in std::iter::once(&selection.first_field).chain(&selection.second_field)
                {
                    let editor = field.read(cx).editor().clone();
                    editor.set_read_only(busy, cx);
                }
            }
            cx.notify();
        }
    }

    fn draft_changed(&mut self, cx: &mut Context<Self>) {
        let Some(inspector) = &mut self.inspector else {
            return;
        };
        let (Some(snapshot), Some(selection)) = (&inspector.snapshot, &inspector.selection) else {
            return;
        };
        let component = &snapshot.components[selection.index];
        let first = selection.first_field.read(cx).text(cx);
        self.dirty =
            if let (Some(second), Some([x, y])) = (&selection.second_field, component.position) {
                first.trim().parse::<f64>().ok() != Some(x)
                    || second.read(cx).text(cx).trim().parse::<f64>().ok() != Some(y)
            } else {
                first != component.value
            };
        inspector.message = self.dirty.then(|| {
            (
                "Unsaved edit. Save or discard before changing selection or running checks.".into(),
                Color::Muted,
            )
        });
        if self.dirty {
            self.check_job = None;
            self.report = None;
            self.showing_report = false;
        }
        cx.emit(());
        cx.notify();
    }

    fn select_component(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.dirty || self.kicad_busy() {
            return;
        }
        let Some(inspector) = self.inspector.as_mut().filter(|inspector| !inspector.busy) else {
            return;
        };
        let Some(component) = inspector
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.components.get(index))
        else {
            return;
        };
        let mut field = |label, value: &str| {
            cx.new(|cx| {
                let input = InputField::new(window, cx, label).label(label);
                input.set_text(value, window, cx);
                input
            })
        };
        let (first_field, second_field) = if let Some([x, y]) = component.position {
            (
                field("X (mm)", &x.to_string()),
                Some(field("Y (mm)", &y.to_string())),
            )
        } else {
            (field("Symbol value", &component.value), None)
        };
        let subscriptions = std::iter::once(&first_field)
            .chain(&second_field)
            .map(|field| {
                let editor = field.read(cx).editor().clone();
                let document = cx.weak_entity();
                editor.subscribe(
                    Box::new(move |event, _, cx| {
                        if event == ErasedEditorEvent::BufferEdited
                            && let Some(document) = document.upgrade()
                        {
                            document.update(cx, |document, cx| document.draft_changed(cx));
                        }
                    }),
                    window,
                    cx,
                )
            })
            .collect();
        first_field.read(cx).focus_handle(cx).focus(window, cx);
        inspector.selection = Some(Selection {
            _subscriptions: subscriptions,
            index,
            first_field,
            second_field,
        });
        inspector.message = None;
        cx.notify();
    }

    fn pending_edit(&self, cx: &App) -> Result<Edit> {
        let inspector = self.inspector.as_ref().context("Inspector closed")?;
        let snapshot = inspector.snapshot.as_ref().context("Reload the design.")?;
        let selection = inspector
            .selection
            .as_ref()
            .context("Select a component.")?;
        let component = &snapshot.components[selection.index];
        let first = selection.first_field.read(cx).text(cx);
        let change = if let Some(second) = &selection.second_field {
            let second = second.read(cx).text(cx);
            let coordinates = [first.trim().parse::<f64>(), second.trim().parse::<f64>()];
            let [Ok(x), Ok(y)] = coordinates else {
                bail!("Enter X and Y in millimeters.");
            };
            ensure!(
                [x, y]
                    .into_iter()
                    .all(|coordinate| coordinate.abs() <= 2147.),
                "X and Y must be finite and within ±2147 mm."
            );
            Change::Position([x, y])
        } else {
            Change::Value(first)
        };
        Ok(Edit {
            revision: snapshot.revision.clone(),
            id: component.id.clone(),
            change,
        })
    }

    pub(super) fn save_component(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let edit = match self.pending_edit(cx) {
            Ok(edit) => edit,
            Err(error) => {
                if let Some(inspector) = &mut self.inspector {
                    inspector.message = Some((format!("{error:#}").into(), Color::Error));
                    cx.notify();
                }
                return Task::ready(Err(error));
            }
        };
        self.set_busy(true, cx);
        let confirm = window.prompt(
            PromptLevel::Warning,
            &format!("Save {} with KiCad 11?", self.filename),
            Some("This may upgrade the native format and prevent older KiCad versions from opening the file. Keep a backup."),
            &["Save", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if !matches!(confirm.await, Ok(0)) {
                this.update(cx, |this, cx| this.set_busy(false, cx))?;
                return Ok(());
            }
            this.update(cx, |this, cx| {
                if let Some(inspector) = &mut this.inspector {
                    inspector.message = Some(("Saving and verifying…".into(), Color::Muted));
                }
                this.run_inspector(Some(edit), cx)
            })?
            .await
        })
    }

    pub(super) fn render_inspector(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        let inspector = self.inspector.as_ref()?;
        let count = inspector
            .snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.components.len());
        let busy = inspector.busy;
        let kicad_busy = self.kicad_busy();
        Some(
            v_flex()
                .w(px(286.))
                .flex_shrink_0()
                .min_h_0()
                .border_l_1()
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().panel_background)
                .child(
                    h_flex()
                        .p_2()
                        .gap_1()
                        .flex_wrap()
                        .child(Label::new(match self.kind {
                            DesignKind::Schematic => "Symbols",
                            DesignKind::Board => "Footprints",
                        }))
                        .child(
                            toolbar_button("reload-components", "Reload")
                                .disabled(kicad_busy || self.dirty)
                                .on_click(cx.listener(|this, _, _, cx| this.load_components(cx))),
                        )
                        .child(
                            toolbar_button("close-inspector", "Close")
                                .disabled(busy || self.dirty)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.inspector = None;
                                    cx.notify();
                                })),
                        ),
                )
                .when_some(inspector.message.as_ref(), |panel, (message, color)| {
                    panel.child(
                        div().px_2().pb_2().child(
                            Label::new(message.clone())
                                .size(LabelSize::Small)
                                .color(*color),
                        ),
                    )
                })
                .when_some(inspector.selection.as_ref(), |panel, selection| {
                    let component =
                        &inspector.snapshot.as_ref().unwrap().components[selection.index];
                    panel.child(
                        v_flex()
                            .px_2()
                            .pb_2()
                            .gap_1()
                            .child(Label::new(component.reference.clone()))
                            .child(selection.first_field.clone())
                            .when_some(selection.second_field.clone(), |form, input| {
                                form.child(input).child(
                                    Label::new("Traces are not rerouted. Run DRC after moving.")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                            })
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        toolbar_button("save-component", "Save")
                                            .disabled(kicad_busy || !self.dirty)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                this.focus_handle.dispatch_action(
                                                    &crate::Save { save_intent: None },
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        toolbar_button("discard-component", "Discard")
                                            .disabled(kicad_busy || !self.dirty)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.dirty = false;
                                                cx.emit(());
                                                this.load_components(cx);
                                            })),
                                    ),
                            ),
                    )
                })
                .child(
                    uniform_list(
                        "kicad-components",
                        count,
                        cx.processor(|this, range: Range<usize>, _, cx| {
                            let Some(inspector) = &this.inspector else {
                                return Vec::new();
                            };
                            let Some(snapshot) = &inspector.snapshot else {
                                return Vec::new();
                            };
                            range
                                .map(|index| {
                                    let component = &snapshot.components[index];
                                    let selected = inspector
                                        .selection
                                        .as_ref()
                                        .is_some_and(|selection| selection.index == index);
                                    ListItem::new(SharedString::from(component.id.clone()))
                                        .child(Label::new(component.reference.clone()))
                                        .toggle_state(selected)
                                        .disabled(this.kicad_busy() || this.dirty)
                                        .end_slot(
                                            Label::new(component.value.clone())
                                                .size(LabelSize::Small)
                                                .color(Color::Muted)
                                                .truncate(),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.select_component(index, window, cx)
                                        }))
                                })
                                .collect()
                        }),
                    )
                    .flex_1()
                    .min_h_0(),
                ),
        )
    }
}

async fn run_bridge(
    path: &Path,
    edit: Option<Edit>,
    executor: &BackgroundExecutor,
) -> Result<DesignSnapshot> {
    let python = env::var_os("IEE_KICAD_PYTHON")
        .context("Set IEE_KICAD_PYTHON to the KiCad 11 IPC Python executable to edit designs.")?;
    let cli = env::var_os("IEE_KICAD_CLI")
        .context("Set IEE_KICAD_CLI to the KiCad 11 kicad-cli executable to edit designs.")?;
    ensure!(
        Path::new(&cli).is_absolute() && Path::new(&python).is_absolute(),
        "IEE_KICAD_CLI and IEE_KICAD_PYTHON must be absolute paths."
    );
    let mut command = new_command(python);
    command
        .kill_on_drop(true)
        .args(["-I", "-c", include_str!("ipc.py")])
        .arg(cli)
        .arg(path)
        .arg(serde_json::to_string(&edit)?);
    let output = futures_lite::future::race(
        async {
            command
                .output()
                .await
                .context("Could not run the KiCad 11 IPC Python executable")
        },
        async {
            executor.timer(super::CLI_TIMEOUT).await;
            Err(anyhow!(
                "KiCad timed out. Check the saved file before retrying."
            ))
        },
    )
    .await?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        if let Some(error) = error.lines().rev().find(|line| !line.trim().is_empty()) {
            bail!("{error}");
        }
        bail!("KiCad 11 IPC failed ({})", output.status);
    }
    serde_json::from_slice(&output.stdout).context("Invalid response from the KiCad 11 IPC client")
}
