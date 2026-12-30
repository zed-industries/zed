use crate::{NewFile, Pane, ToggleFileFinder, Workspace};
use collections::BTreeMap;
use db::kvp::KeyValueStore;
use gpui::{App, Entity, Focusable, Global, StatefulInteractiveElement, WeakEntity};
use ui::{Disclosure, Headline, Tab, TabBar, Tooltip, prelude::*};
use util::{ResultExt as _, rel_path::RelPath};

const OPEN_GROUPS_KEY: &str = "workbench_groups";

/// The workbenches of one discipline or topic, in the order of the work.
struct WorkbenchGroup {
    title: &'static str,
    /// Names the group in the stored state, and in tests.
    key: &'static str,
    kinds: &'static [WorkbenchKind],
    topics: &'static [WorkbenchGroup],
}

const WORKBENCH_GROUPS: &[WorkbenchGroup] = &[
    WorkbenchGroup {
        title: "Mechanical",
        key: "mechanical",
        kinds: &[
            WorkbenchKind::MechanicalCad,
            WorkbenchKind::MechanismSimulation,
            WorkbenchKind::HeatTransfer,
        ],
        topics: &[WorkbenchGroup {
            title: "Aerodynamics",
            key: "aerodynamics",
            kinds: &[WorkbenchKind::WingDesign, WorkbenchKind::PropellerDesign],
            topics: &[],
        }],
    },
    WorkbenchGroup {
        title: "Electronics",
        key: "electronics",
        kinds: &[
            WorkbenchKind::ElectronicsSimulation,
            WorkbenchKind::ElectricalCad,
        ],
        topics: &[],
    },
    WorkbenchGroup {
        title: "Control",
        key: "control",
        kinds: &[WorkbenchKind::ControlDesign],
        topics: &[],
    },
    WorkbenchGroup {
        title: "Software",
        key: "software",
        kinds: &[WorkbenchKind::Programming],
        topics: &[],
    },
];

/// The groups that a person closed or opened. The others are open.
#[derive(Default)]
struct OpenGroups(BTreeMap<String, bool>);

impl Global for OpenGroups {}

fn is_group_open(key: &str, cx: &App) -> bool {
    let changed = match cx.try_global::<OpenGroups>() {
        Some(groups) => groups.0.get(key).copied(),
        None => stored_groups(cx).get(key).copied(),
    };
    changed.unwrap_or(true)
}

fn stored_groups(cx: &App) -> BTreeMap<String, bool> {
    KeyValueStore::global(cx)
        .read_kvp(OPEN_GROUPS_KEY)
        .log_err()
        .flatten()
        .and_then(|text| serde_json::from_str(&text).log_err())
        .unwrap_or_default()
}

fn toggle_group(key: &'static str, cx: &mut App) {
    let is_open = is_group_open(key, cx);
    if !cx.has_global::<OpenGroups>() {
        let stored = stored_groups(cx);
        cx.set_global(OpenGroups(stored));
    }
    let groups = &mut cx.global_mut::<OpenGroups>().0;
    groups.insert(key.to_owned(), !is_open);
    let Some(text) = serde_json::to_string(groups).log_err() else {
        return;
    };
    let store = KeyValueStore::global(cx);
    cx.background_spawn(async move { store.write_kvp(OPEN_GROUPS_KEY.to_owned(), text).await })
        .detach_and_log_err(cx);
}

/// The environment that owns a center pane's document tabs and file actions.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum WorkbenchKind {
    #[default]
    Programming,
    ElectricalCad,
    MechanicalCad,
    ElectronicsSimulation,
    MechanismSimulation,
    ControlDesign,
    WingDesign,
    PropellerDesign,
    HeatTransfer,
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
            Self::ControlDesign => "Control Design",
            Self::WingDesign => "Wing Design",
            Self::PropellerDesign => "Propeller Design",
            Self::HeatTransfer => "Heat Transfer",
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
            Self::ControlDesign => "control-design",
            Self::WingDesign => "wing-design",
            Self::PropellerDesign => "propeller-design",
            Self::HeatTransfer => "heat-transfer",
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
            "control-design" => Self::ControlDesign,
            "wing-design" => Self::WingDesign,
            "propeller-design" => Self::PropellerDesign,
            "heat-transfer" => Self::HeatTransfer,
            _ => Self::Picker,
        }
    }

    /// The available environments that can open a file with this project-relative path.
    pub fn all_for_path(path: &RelPath, cx: &App) -> Vec<Self> {
        fn collect(groups: &[WorkbenchGroup], kinds: &mut Vec<WorkbenchKind>) {
            for group in groups {
                kinds.extend(group.kinds);
                collect(group.topics, kinds);
            }
        }
        let mut kinds = Vec::new();
        collect(WORKBENCH_GROUPS, &mut kinds);
        kinds.retain(|kind| {
            kind.accepts_path(path)
                && (*kind == Self::Programming || crate::registered_workbench(*kind, cx).is_some())
        });
        kinds
    }

    /// Whether the environment can open a file with this project-relative path.
    pub fn accepts_path(self, path: &RelPath) -> bool {
        self.accepts_extension(path.extension())
    }

    pub fn accepts_extension(self, extension: Option<&str>) -> bool {
        self == Self::Programming
            || extension.is_some_and(|extension| {
                self.extensions()
                    .iter()
                    .any(|accepted| extension.eq_ignore_ascii_case(accepted))
            })
    }

    /// The files that an engineering engine opens.
    pub(crate) fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Programming | Self::Picker => &[],
            Self::ElectricalCad => &["kicad_sch", "kicad_pcb"],
            Self::MechanicalCad => &["sc", "step", "stp"],
            Self::ElectronicsSimulation => &["circuit"],
            Self::MechanismSimulation => &["mechanism"],
            Self::ControlDesign => &["control"],
            Self::WingDesign => &["wing"],
            Self::PropellerDesign => &["propeller"],
            Self::HeatTransfer => &["heat"],
        }
    }

    /// What the menus call a file of the workbench.
    pub(crate) fn document(self) -> &'static str {
        match self {
            Self::Programming | Self::Picker => "Project",
            Self::ElectricalCad => "KiCad",
            Self::MechanicalCad => "Part",
            Self::ElectronicsSimulation => "Circuit",
            Self::MechanismSimulation => "Mechanism",
            Self::ControlDesign => "Controller",
            Self::WingDesign => "Wing",
            Self::PropellerDesign => "Propeller",
            Self::HeatTransfer => "Heat Estimate",
        }
    }

    /// Whether an engineering engine opens the files, instead of an editor.
    pub(crate) fn is_engineering(self) -> bool {
        !matches!(self, Self::Programming | Self::Picker)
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
        .flex_initial()
        .min_w_0()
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
    let join = can_join.then(|| {
        let workspace = weak_workspace.clone();
        let pane = pane.downgrade();
        Button::new("join-workbench-groups", "Join All")
            .tooltip(Tooltip::text("Return to one group without closing tabs"))
            .on_click(move |_, window, cx| {
                if let (Some(workspace), Some(pane)) = (workspace.upgrade(), pane.upgrade()) {
                    workspace.update(cx, |workspace, cx| {
                        if workspace.center.contains(&pane) && workspace.center.panes().len() > 1 {
                            workspace.activate_workbench_tab(&pane, pane.entity_id(), window, cx);
                            workspace.join_all_panes(window, cx);
                        }
                    });
                }
            })
    });
    let pane = pane.downgrade();
    let new_tab = div()
        .flex_none()
        .px_1()
        .debug_selector(|| "new-workbench-tab".into())
        .child(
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
        );
    TabBar::new("workbench-bar")
        .child(h_flex().w_full().child(strip).child(new_tab))
        .when_some(join, |bar, join| bar.end_child(join))
}

fn render_group(
    group: &'static WorkbenchGroup,
    is_topic: bool,
    workspace: &WeakEntity<Workspace>,
    pane: &WeakEntity<Pane>,
    cx: &App,
) -> AnyElement {
    let is_open = is_group_open(group.key, cx);
    let toggle = {
        let pane = pane.clone();
        move |cx: &mut App| {
            toggle_group(group.key, cx);
            pane.update(cx, |_, cx| cx.notify()).log_err();
        }
    };
    let header = h_flex()
        .id(group.key)
        .debug_selector(|| format!("workbench-group-{}", group.key))
        .w_full()
        .gap_1()
        .cursor_pointer()
        .child(Disclosure::new((group.key, 0usize), is_open))
        .child(Label::new(group.title).size(if is_topic {
            LabelSize::Small
        } else {
            LabelSize::Default
        }))
        .on_click(move |_, _, cx| toggle(cx));
    let content = is_open.then(|| {
        v_flex()
            .w_full()
            .pl_5()
            .gap_0p5()
            .children(
                group
                    .kinds
                    .iter()
                    .map(|kind| render_choice(*kind, workspace, pane)),
            )
            .children(
                group
                    .topics
                    .iter()
                    .map(|topic| render_group(topic, true, workspace, pane, cx)),
            )
    });
    v_flex()
        .w_full()
        .gap_0p5()
        .child(header)
        .children(content)
        .into_any_element()
}

fn render_choice(
    kind: WorkbenchKind,
    workspace: &WeakEntity<Workspace>,
    pane: &WeakEntity<Pane>,
) -> impl IntoElement {
    let id = format!("open-{}", kind.storage_key());
    let (workspace, pane) = (workspace.clone(), pane.clone());
    div()
        .debug_selector({
            let id = id.clone();
            move || id
        })
        .child(
            Button::new(id, kind.title())
                .tab_index(0isize)
                .on_click(move |_, window, cx| {
                    if let (Some(workspace), Some(pane)) = (workspace.upgrade(), pane.upgrade()) {
                        workspace.update(cx, |workspace, cx| {
                            workspace.choose_workbench(&pane, kind, window, cx);
                        });
                    }
                }),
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
    let body = match kind {
        WorkbenchKind::Picker => v_flex()
            .gap_4()
            .child(Headline::new("Open a Workbench"))
            .child(Label::new("Choose an environment for this tab.").color(Color::Muted))
            .child(
                v_flex().w_full().gap_2().children(
                    WORKBENCH_GROUPS
                        .iter()
                        .map(|group| render_group(group, false, &workspace, &pane, cx)),
                ),
            ),
        _ => v_flex()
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
                    WorkbenchKind::ControlDesign => "Open a controller, or start a new design.",
                    WorkbenchKind::WingDesign => "Open a wing, or start a new design.",
                    WorkbenchKind::PropellerDesign => "Open a propeller, or start a new design.",
                    WorkbenchKind::HeatTransfer => "Open a heat estimate, or start a new design.",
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
