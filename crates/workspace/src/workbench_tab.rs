use crate::{NewFile, Pane, ToggleFileFinder, Workspace};
use gpui::{App, Entity, Focusable, StatefulInteractiveElement, WeakEntity};
use ui::{Headline, Tab, TabBar, Tooltip, prelude::*};
use util::rel_path::RelPath;

const UNAVAILABLE_WORKBENCHES: &[&str] = &[
    "Embedded Development",
    "Architecture and BIM",
    "Fluid Dynamics (CFD)",
    "Finite Element Analysis (FEA)",
    "Manufacturing (CAM)",
    "Systems Engineering",
    "Diagramming",
    "Flight Simulation",
    "Robotics and Multibody Simulation",
];

/// The environment that owns a center pane's document tabs and file actions.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum WorkbenchKind {
    #[default]
    Programming,
    ElectricalCad,
    MechanicalCad,
    ElectronicsSimulation,
    MechanismSimulation,
    Picker,
}

impl WorkbenchKind {
    pub fn title(self) -> &'static str {
        match self {
            Self::Programming => "Programming",
            Self::ElectricalCad => "Electrical CAD",
            Self::MechanicalCad => "Mechanical CAD",
            Self::ElectronicsSimulation => "Electronics Simulation",
            Self::MechanismSimulation => "Mechanism Simulation",
            Self::Picker => "New Tab",
        }
    }

    pub(crate) fn storage_key(self) -> &'static str {
        match self {
            Self::Programming => "programming",
            Self::ElectricalCad => "electrical-cad",
            Self::MechanicalCad => "mechanical-cad",
            Self::ElectronicsSimulation => "electronics-simulation",
            Self::MechanismSimulation => "mechanism-simulation",
            Self::Picker => "picker",
        }
    }

    pub(crate) fn from_storage_key(key: &str) -> Self {
        match key {
            "programming" => Self::Programming,
            "electrical-cad" => Self::ElectricalCad,
            "mechanical-cad" => Self::MechanicalCad,
            "electronics-simulation" => Self::ElectronicsSimulation,
            "mechanism-simulation" => Self::MechanismSimulation,
            _ => Self::Picker,
        }
    }

    /// Whether the environment can open a file with this project-relative path.
    pub fn accepts_path(self, path: &RelPath) -> bool {
        self.accepts_extension(path.extension())
    }

    pub fn accepts_extension(self, extension: Option<&str>) -> bool {
        match self {
            Self::Programming => true,
            Self::ElectricalCad => extension.is_some_and(|extension| {
                extension.eq_ignore_ascii_case("kicad_sch")
                    || extension.eq_ignore_ascii_case("kicad_pcb")
            }),
            Self::MechanicalCad => {
                extension.is_some_and(|extension| extension.eq_ignore_ascii_case("sc"))
            }
            Self::ElectronicsSimulation => {
                extension.is_some_and(|extension| extension.eq_ignore_ascii_case("circuit"))
            }
            Self::MechanismSimulation => {
                extension.is_some_and(|extension| extension.eq_ignore_ascii_case("mechanism"))
            }
            Self::Picker => false,
        }
    }

    /// Whether an engineering engine opens the files, instead of an editor.
    pub(crate) fn is_engineering(self) -> bool {
        matches!(
            self,
            Self::ElectricalCad
                | Self::MechanicalCad
                | Self::ElectronicsSimulation
                | Self::MechanismSimulation
        )
    }
}

pub(crate) fn render_strip(
    workspace: &Entity<Workspace>,
    pane: &Entity<Pane>,
    kind: WorkbenchKind,
    cx: &App,
) -> TabBar {
    let tabs = workspace.read(cx).workbench_tabs_for(pane);
    let can_close = tabs.len() > 1 || kind != WorkbenchKind::Picker;
    let can_join = workspace.read(cx).center.panes().len() > 1;
    let weak_workspace = workspace.downgrade();
    let strip = h_flex()
        .id("workbench-tabs")
        .debug_selector(|| "workbench-tabs".into())
        .w_full()
        .overflow_x_scroll()
        .children(tabs.iter().map(|tab| {
            let selected = tab == pane;
            let tab_kind = if selected {
                kind
            } else {
                tab.read(cx).workbench_kind()
            };
            let title = tab_kind.title();
            let tab_id = tab.entity_id();
            Tab::new(("workbench", tab_id))
                .toggle_state(selected)
                .child(Label::new(title).size(LabelSize::Small).single_line())
                .end_slot::<IconButton>(can_close.then(|| {
                    let from = pane.downgrade();
                    let workspace = weak_workspace.clone();
                    IconButton::new(("close-workbench", tab_id), IconName::Close)
                        .icon_size(IconSize::XSmall)
                        .aria_label(format!("Close {title} Workbench"))
                        .tooltip(Tooltip::text("Close Workbench"))
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            if let (Some(workspace), Some(from)) =
                                (workspace.upgrade(), from.upgrade())
                            {
                                workspace.update(cx, |workspace, cx| {
                                    workspace.close_workbench_tab(from, tab_id, window, cx);
                                });
                            }
                        })
                }))
                .on_click({
                    let from = pane.downgrade();
                    let workspace = weak_workspace.clone();
                    move |_, window, cx| {
                        if let (Some(workspace), Some(from)) = (workspace.upgrade(), from.upgrade())
                        {
                            workspace.update(cx, |workspace, cx| {
                                workspace.activate_workbench_tab(&from, tab_id, window, cx);
                            });
                        }
                    }
                })
        }));
    let actions = h_flex().flex_none().gap_1().when(can_join, |row| {
        let workspace = weak_workspace.clone();
        let pane = pane.downgrade();
        row.child(
            Button::new("join-workbench-groups", "Join All")
                .tooltip(Tooltip::text("Return to one group without closing tabs"))
                .on_click(move |_, window, cx| {
                    if let (Some(workspace), Some(pane)) = (workspace.upgrade(), pane.upgrade()) {
                        workspace.update(cx, |workspace, cx| {
                            if workspace.center.contains(&pane)
                                && workspace.center.panes().len() > 1
                            {
                                workspace.activate_workbench_tab(
                                    &pane,
                                    pane.entity_id(),
                                    window,
                                    cx,
                                );
                                workspace.join_all_panes(window, cx);
                            }
                        });
                    }
                }),
        )
    });
    let pane = pane.downgrade();
    TabBar::new("workbench-bar").child(strip).end_child(
        actions.child(
            IconButton::new("new-workbench-tab", IconName::Plus)
                .icon_size(IconSize::Small)
                .aria_label("New Workbench Tab")
                .tooltip(Tooltip::text("New Workbench Tab"))
                .on_click(move |_, window, cx| {
                    if let (Some(workspace), Some(pane)) =
                        (weak_workspace.upgrade(), pane.upgrade())
                    {
                        workspace.update(cx, |workspace, cx| {
                            workspace.open_workbench_tab(&pane, window, cx);
                        });
                    }
                }),
        ),
    )
}

pub(crate) fn render_empty(
    kind: WorkbenchKind,
    workspace: WeakEntity<Workspace>,
    pane: WeakEntity<Pane>,
    cx: &App,
) -> AnyElement {
    let new_document =
        crate::registered_workbench(kind, cx).and_then(|workbench| workbench.new_document);
    let body =
        match kind {
            WorkbenchKind::Picker => v_flex()
                .gap_4()
                .child(Headline::new("Open a Workbench"))
                .child(Label::new("Choose an environment for this tab.").color(Color::Muted))
                .child(
                    h_flex().flex_wrap().gap_2().children(
                        [
                            (WorkbenchKind::Programming, "open-programming-workbench"),
                            (WorkbenchKind::ElectricalCad, "open-electrical-workbench"),
                            (WorkbenchKind::MechanicalCad, "open-mechanical-workbench"),
                            (
                                WorkbenchKind::ElectronicsSimulation,
                                "open-simulation-workbench",
                            ),
                            (
                                WorkbenchKind::MechanismSimulation,
                                "open-mechanism-workbench",
                            ),
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(index, (kind, id))| {
                            let workspace = workspace.clone();
                            let pane = pane.clone();
                            div().debug_selector(move || id.into()).child(
                                Button::new(id, kind.title())
                                    .tab_index(index as isize)
                                    .style(ButtonStyle::Outlined)
                                    .on_click(move |_, window, cx| {
                                        if let (Some(workspace), Some(pane)) =
                                            (workspace.upgrade(), pane.upgrade())
                                        {
                                            workspace.update(cx, |workspace, cx| {
                                                workspace.choose_workbench(&pane, kind, window, cx);
                                            });
                                        }
                                    }),
                            )
                        }),
                    ),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .child(Label::new("Not Available in This Build"))
                        .children(UNAVAILABLE_WORKBENCHES.iter().map(|name| {
                            Label::new(*name).size(LabelSize::Small).color(Color::Muted)
                        })),
                ),
            WorkbenchKind::Programming
            | WorkbenchKind::ElectricalCad
            | WorkbenchKind::MechanicalCad
            | WorkbenchKind::ElectronicsSimulation
            | WorkbenchKind::MechanismSimulation => v_flex()
                .gap_4()
                .child(Headline::new(kind.title()))
                .child(
                    Label::new(match kind {
                        WorkbenchKind::ElectricalCad => {
                            "Open a KiCad schematic or board, or start a new design."
                        }
                        WorkbenchKind::MechanicalCad => {
                            "Open a SolidCraft part, or start a new design."
                        }
                        WorkbenchKind::ElectronicsSimulation => {
                            "Open a circuit, or start a new design."
                        }
                        WorkbenchKind::MechanismSimulation => {
                            "Open a mechanism, or start a new design."
                        }
                        _ => "Open a project file or start an untitled file.",
                    })
                    .color(Color::Muted),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("workbench-open-file", "Open File…")
                                .tab_index(0isize)
                                .style(ButtonStyle::Outlined)
                                .on_click({
                                    let pane = pane.clone();
                                    move |_, window, cx| {
                                        if let Some(pane) = pane.upgrade() {
                                            window.focus(&pane.focus_handle(cx), cx);
                                            window.dispatch_action(
                                                Box::new(ToggleFileFinder::default()),
                                                cx,
                                            );
                                        }
                                    }
                                }),
                        )
                        .when_some(new_document, |row, (label, action)| {
                            let pane = pane.clone();
                            row.child(
                                Button::new("workbench-new-document", label)
                                    .tab_index(1isize)
                                    .on_click(move |_, window, cx| {
                                        if let Some(pane) = pane.upgrade() {
                                            window.focus(&pane.focus_handle(cx), cx);
                                            window.dispatch_action(action(), cx);
                                        }
                                    }),
                            )
                        })
                        .when(kind == WorkbenchKind::Programming, |row| {
                            row.child(
                                Button::new("workbench-new-file", "New File")
                                    .tab_index(1isize)
                                    .on_click(move |_, window, cx| {
                                        if let Some(pane) = pane.upgrade() {
                                            window.focus(&pane.focus_handle(cx), cx);
                                            window.dispatch_action(Box::new(NewFile), cx);
                                        }
                                    }),
                            )
                        }),
                ),
        };
    v_flex()
        .id("workbench-empty")
        .size_full()
        .overflow_y_scroll()
        .items_center()
        .bg(cx.theme().colors().editor_background)
        .child(body.w_full().max_w_128().p_8())
        .into_any_element()
}
