mod agents_section;
mod android_device_manager;
mod device_location_modal;
mod device_toolkit;
mod flows_section;
mod ios_device_manager;
mod thread_switcher;

use device_location_modal::{DeviceLocation, DeviceLocationModal};
use ios_device_manager::{IosDeviceManagerModal, IosManagerEntry};
use ios_simulator::{IosSimulatorEvent, IosSimulatorManager, XcodeStatus};

use acp_thread::ThreadStatus;
use action_log::DiffStats;
use agent::{ThreadStore, ZED_AGENT_ID};
use agent_client_protocol::v2::schema as acp;
use agent_settings::{AgentSettings, THREADS_LIST_MAX_WIDTH, THREADS_LIST_MIN_WIDTH};
use agent_ui::terminal_thread_metadata_store::{
    TerminalThreadMetadata, TerminalThreadMetadataStore, terminal_title_prefix,
};
use agent_ui::thread_metadata_store::{
    ThreadMetadata, ThreadMetadataStore, WorktreePaths, worktree_info_from_thread_paths,
};
use agent_ui::threads_archive_view::{
    ThreadsArchiveView, ThreadsArchiveViewEvent, format_history_entry_timestamp,
    fuzzy_match_positions,
};
use agent_ui::{
    AcpThreadImportOnboarding, Agent, AgentPanel, AgentPanelEvent, AgentThreadSource,
    ArchiveSelectedThread, CrossChannelImportOnboarding, DEFAULT_THREAD_TITLE, NewTerminalThread,
    NewThread, RenameSelectedThread, TerminalId, ThreadId, ThreadImportModal,
    ThreadTitleRegenerationResult, channels_with_threads, import_threads_from_other_channels,
};
use agent_ui::{MessageEditorEvent, StateChange, thread_worktree_archive};
use android_device_manager::{AndroidDeviceManagerModal, ManagerEntry};
use android_sdk::{
    AndroidSdkManager, AndroidSdkState, PrepareJob, PrepareRequest, emulator_key_for_keystroke,
    format_bytes,
};
use anyhow::Context as _;
use chrono::{DateTime, Utc};
use editor::Editor;
use feature_flags::{
    AgentThreadWorktreeLabel, AgentThreadWorktreeLabelFlag, FeatureFlag, FeatureFlagAppExt as _,
};
use fs::Fs;

use gpui::{
    Action as _, AnyElement, App, AsyncApp, BackgroundExecutor, Bounds, ClickEvent, ClipboardItem,
    Context, DismissEvent, Entity, EntityId, FocusHandle, Focusable, FontWeight, Hsla, KeyContext,
    KeyDownEvent, ListState, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ObjectFit, Pixels, Point, Render, Role, SharedString, Stateful, StyledImage as _, Task,
    TaskExt, WeakEntity, Window, WindowBackgroundAppearance, WindowHandle, canvas, img,
    linear_color_stop, linear_gradient, list, prelude::*, px,
};
use i18n::t;
use itertools::Itertools;
use language_model::LanguageModelRegistry;
use menu::{
    Cancel, Confirm, SelectChild, SelectFirst, SelectLast, SelectNext, SelectParent, SelectPrevious,
};
use notifications::status_toast::StatusToast;
use project::project_settings::ProjectSettings;
use project::{AgentId, AgentRegistryStore, Event as ProjectEvent, WorktreeId};
use recent_projects::{RecentProjects, sidebar_recent_projects::SidebarRecentProjects};
use remote::RemoteConnectionOptions;

use serde::{Deserialize, Serialize};
use settings::{Settings as _, SettingsStore};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::mem;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use task::{
    HideStrategy, RevealStrategy, RevealTarget, SaveStrategy, Shell, SpawnInTerminal, TaskId,
};

use theme::ActiveTheme;
use ui::{
    AgentThreadStatus, ButtonLike, CommonAnimationExt, ContextMenu, ContextMenuEntry, EmptyState,
    EmptyStateTone, GradientFade, HeaderBar, HighlightedLabel, IconPosition, KeyBinding,
    PopoverMenu, PopoverMenuHandle, ProjectEmptyState, ScrollAxes, Scrollbars, Tab, ThreadItem,
    ThreadItemWorktreeInfo, TintColor, Tooltip, WithScrollbar, card, prelude::*, primary_button,
    progress_line, render_modifiers, right_click_menu, secondary_button, text_field,
};
use unicode_segmentation::UnicodeSegmentation as _;
use util::ResultExt as _;
use util::path_list::PathList;
use util::paths::PathExt as _;
use workspace::{
    CloseWindow, FocusWorkspaceSidebar, MoveProjectDown, MoveProjectUp, MultiWorkspace,
    MultiWorkspaceEvent, NextProject, NextThread, Open, OpenDevices, OpenMode, PreviousProject,
    PreviousThread, ProjectGroupKey, RemovalIntent, SaveIntent, Sidebar as WorkspaceSidebar,
    SidebarSide, Toast, ToggleWorkspaceSidebar, Workspace, WorkspaceSettings,
    dock::{DockPosition, Panel, PanelEvent, PanelSizeState},
    notifications::NotificationId,
    sidebar_side_context_menu,
};

use git_ui_core::worktree_labels::workspace_menu_worktree_labels;
use git_ui_core::worktree_picker::WorktreePicker;
use git_ui_core::worktree_service::{RemoteBranchName, worktree_create_targets};
use zed_actions::editor::{MoveDown, MoveUp};
use zed_actions::{CreateWorktree, NewWorktreeBranchTarget, OpenRecent};

use zed_actions::agents_sidebar::{FocusSidebarFilter, ToggleThreadSwitcher};

use crate::thread_switcher::{
    ThreadSwitcher, ThreadSwitcherEntry, ThreadSwitcherEvent, ThreadSwitcherSelection,
    ThreadSwitcherTerminalEntry, ThreadSwitcherThreadEntry,
};

#[cfg(test)]
mod sidebar_tests;

gpui::actions!(
    agents_sidebar,
    [
        /// Creates a new thread in the currently selected or active project group.
        NewThreadInGroup,
        /// Toggles between the thread list and the thread history.
        ToggleThreadHistory,
    ]
);

gpui::actions!(
    dev,
    [
        /// Dumps multi-workspace state (projects, worktrees, active threads) into a new buffer.
        DumpWorkspaceInfo,
    ]
);

gpui::actions!(
    devices,
    [
        /// Pastes the clipboard into the focused field on the device.
        PasteIntoDevice,
        /// Copies the device's current selection.
        CopyFromDevice,
    ]
);

/// How often the host and simulator pasteboards are reconciled. Slow enough to be free, fast
/// enough that a copy on one side is there by the time the user reaches for paste on the other.
const IOS_PASTEBOARD_SYNC_INTERVAL: Duration = Duration::from_millis(750);
const IOS_PASTEBOARD_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const IOS_REBOOT_POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum SerializedSidebarView {
    #[default]
    ThreadList,
    #[serde(alias = "Archive")]
    History,
    Devices,
}

/// The iOS simulator runs through Xcode and SimulatorKit, so only macOS has it.
pub(crate) const IOS_SIMULATOR_SUPPORTED: bool = cfg!(target_os = "macos");

#[derive(Clone, Copy, PartialEq, Eq)]
enum DevicePlatform {
    Android,
    Ios,
}

impl Default for DevicePlatform {
    fn default() -> Self {
        if IOS_SIMULATOR_SUPPORTED {
            Self::Ios
        } else {
            Self::Android
        }
    }
}

/// What a devices instance shows: one of the tabs in its header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum DeviceInstanceKind {
    Android,
    Ios,
}

impl DeviceInstanceKind {
    /// The tabs this system can show.
    #[cfg(target_os = "macos")]
    const ALL: &'static [Self] = &[Self::Android, Self::Ios];
    #[cfg(not(target_os = "macos"))]
    const ALL: &'static [Self] = &[Self::Android];

    fn label(self) -> &'static str {
        match self {
            Self::Android => "Android",
            Self::Ios => "iOS",
        }
    }

    fn icon(self) -> IconName {
        IconName::Smartphone
    }

    fn platform(self) -> DevicePlatform {
        match self {
            Self::Android => DevicePlatform::Android,
            Self::Ios => DevicePlatform::Ios,
        }
    }
}

/// An in-progress pointer gesture on the Android emulator screen. When the
/// emulator's gRPC touch channel is available, down/move/up events are
/// forwarded as they happen; otherwise the gesture is resolved into an adb
/// tap or swipe on mouse-up.
struct AndroidPointerDown {
    down_position: Point<Pixels>,
    last_position: Point<Pixels>,
    started_at: std::time::Instant,
    via_grpc_touch: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct IosSimulatorDevice {
    name: String,
    udid: String,
    state: String,
    /// Read from the runtime the device is listed under, e.g. `iOS 26.0`, since simctl does
    /// not repeat it on the device itself.
    #[serde(skip)]
    os_version: Option<String>,
}

impl IosSimulatorDevice {
    fn is_booted(&self) -> bool {
        self.state == "Booted"
    }

    fn status(&self) -> DeviceStatus {
        match self.state.as_str() {
            "Booted" => DeviceStatus::Running,
            "Booting" => DeviceStatus::Booting,
            _ => DeviceStatus::Shutdown,
        }
    }
}

/// Turns a simctl runtime identifier such as `com.apple.CoreSimulator.SimRuntime.iOS-26-0`
/// into the `iOS 26.0` shown next to the device name.
#[cfg(target_os = "macos")]
fn ios_runtime_version(runtime: &str) -> Option<String> {
    let (_, version) = runtime.rsplit_once("SimRuntime.")?;
    let (platform, number) = version.split_once('-')?;
    Some(format!("{platform} {}", number.replace('-', ".")))
}

/// Where a device is in its lifecycle, as shown by the chip in the device picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeviceStatus {
    Running,
    Booting,
    Shutdown,
    /// The AVD's system image isn't on disk.
    ImageMissing,
    /// A download or AVD change is running for it.
    Preparing,
    /// The iOS runtime the simulator was created with was removed from the Mac.
    RuntimeMissing,
}

impl DeviceStatus {
    fn label(self) -> SharedString {
        match self {
            DeviceStatus::Running => t!("sidebar.device_status.running"),
            DeviceStatus::Booting => t!("sidebar.device_status.booting"),
            DeviceStatus::Shutdown => t!("sidebar.device_status.shutdown"),
            DeviceStatus::ImageMissing => t!("sidebar.device_status.image_missing"),
            DeviceStatus::Preparing => t!("sidebar.device_status.preparing"),
            DeviceStatus::RuntimeMissing => t!("sidebar.device_status.runtime_missing"),
        }
    }

    fn color(self) -> Color {
        match self {
            DeviceStatus::Running => Color::Success,
            DeviceStatus::Booting => Color::Warning,
            DeviceStatus::Shutdown => Color::Muted,
            DeviceStatus::ImageMissing => Color::Warning,
            DeviceStatus::Preparing => Color::Info,
            DeviceStatus::RuntimeMissing => Color::Warning,
        }
    }
}

/// What the device picker shows for the device it is set to.
struct DevicePickerSummary {
    name: SharedString,
    os_version: Option<SharedString>,
    status: Option<DeviceStatus>,
}

#[derive(Deserialize)]
struct SimctlDeviceList {
    devices: HashMap<String, Vec<IosSimulatorDevice>>,
}

/// The fill of a sidebar row.
///
/// The sidebar is a panel, so its rows sit flush on `panel_background` and gain contrast only from
/// hover and selection. This is also the color a [`GradientFade`] over a row has to fade into, so
/// every caller must read it from here rather than mixing its own shade.
fn sidebar_row_background(cx: &App) -> Hsla {
    cx.theme().colors().panel_background
}

/// The fill of a hovered sidebar row.
fn sidebar_row_hover_background(cx: &App) -> Hsla {
    cx.theme().colors().element_hover
}

/// The fill of the selected thread row: the accent tinted over the island.
///
/// Themes have no key for an accent-tinted selection, so it is mixed here. It is kept opaque
/// because the row's [`GradientFade`] has to fade into it.
fn sidebar_row_selected_background(cx: &App) -> Hsla {
    let colors = cx.theme().colors();
    colors
        .panel_background
        .blend(colors.text_accent.opacity(0.2))
}

/// Marks a list row as selected with a rounded accent fill and accent border, and as
/// keyboard-focused with a full-strength accent border.
///
/// `ThreadItem` paints both states as flat, square-cornered fills of its own, so callers turn
/// those off and frame the row here instead. The border is an overlay rather than a border of
/// the frame so that framing a row does not change its height.
fn sidebar_row_frame(row: AnyElement, is_selected: bool, is_focused: bool, cx: &App) -> AnyElement {
    let colors = cx.theme().colors();
    let border_color = if is_focused {
        Some(colors.border_focused)
    } else if is_selected {
        Some(colors.border_focused.opacity(0.6))
    } else {
        None
    };

    div()
        .w_full()
        .px(DynamicSpacing::Base06.px(cx))
        .child(
            div()
                .relative()
                .w_full()
                .rounded_md()
                .overflow_hidden()
                .when(is_selected, |this| {
                    this.bg(sidebar_row_selected_background(cx))
                })
                .child(row)
                .when_some(border_color, |this, border_color| {
                    this.child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded_md()
                            .border_1()
                            .border_color(border_color),
                    )
                }),
        )
        .into_any_element()
}

/// The shell of an island's single primary action: filled with the accent so it outranks the
/// grouped secondary controls around it.
///
/// Callers attach the click handler only while the action is available; without one the
/// button reads as disabled.
/// A row of the devices instance's + menu: the platform's icon on a raised square, its name and
/// what picking it does. A platform already open elsewhere stays pickable but recedes.
fn instance_menu_entry(
    kind: DeviceInstanceKind,
    description: SharedString,
    dimmed: bool,
    cx: &App,
) -> AnyElement {
    let colors = cx.theme().colors();
    h_flex()
        .w_full()
        .min_w(px(276.))
        .py_1()
        .gap_2p5()
        .when(dimmed, |this| this.opacity(0.55))
        .child(
            div()
                .size(DEVICE_TOOL_SIZE)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .rounded(px(6.))
                .bg(colors.elevated_surface_background)
                .child(
                    Icon::new(kind.icon())
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                ),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    Label::new(kind.label())
                        .size(LabelSize::Small)
                        .weight(FontWeight::MEDIUM),
                )
                .child(
                    Label::new(description)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                ),
        )
        .into_any_element()
}

/// Side of the square tools in the device toolbar and height of its Run button, per the
/// toolkit's Pencil board.
const DEVICE_TOOL_SIZE: Pixels = px(26.);

fn primary_action_button(id: impl Into<ElementId>, enabled: bool, cx: &App) -> Stateful<Div> {
    let colors = cx.theme().colors();
    let fill = colors.border_focused;
    h_flex()
        .id(id)
        .role(Role::Button)
        .flex_none()
        .h(DynamicSpacing::Base28.px(cx))
        .justify_center()
        .gap(DynamicSpacing::Base06.px(cx))
        .rounded(Radius::Sm.rems())
        .bg(fill)
        .text_color(colors.text)
        .map(|this| {
            if enabled {
                this.cursor_pointer()
                    .hover(|style| style.bg(fill.opacity(0.85)))
                    .active(|style| style.bg(fill.opacity(0.7)))
            } else {
                this.opacity(0.5).cursor_not_allowed()
            }
        })
}

/// A group of related secondary controls, set apart from the previous group by a thin divider
/// rather than a raised plate, which made the bar read as a row of separate boxes.
fn toolbar_group(cx: &App) -> Div {
    h_flex()
        .flex_none()
        .items_center()
        .gap(DynamicSpacing::Base02.px(cx))
        .child(
            div()
                .flex_none()
                .w_px()
                .h(DynamicSpacing::Base16.px(cx))
                .mr(DynamicSpacing::Base02.px(cx))
                .bg(cx.theme().colors().border),
        )
}

pub(crate) fn render_device_status_chip(status: DeviceStatus, cx: &App) -> Div {
    let color = status.color();
    let tint = color.color(cx);
    h_flex()
        .flex_none()
        .h(DynamicSpacing::Base20.px(cx))
        .px(DynamicSpacing::Base08.px(cx))
        .gap(DynamicSpacing::Base06.px(cx))
        .rounded_full()
        .bg(tint.opacity(0.12))
        .child(
            div()
                .flex_none()
                .size(DynamicSpacing::Base06.px(cx))
                .rounded_full()
                .bg(tint),
        )
        .child(
            Label::new(status.label())
                .size(LabelSize::XSmall)
                .weight(FontWeight::MEDIUM)
                .color(color),
        )
}

fn render_prepare_step(
    label: SharedString,
    done: bool,
    running: bool,
    progress: Option<android_sdk::DownloadProgress>,
    note: Option<Label>,
    cx: &App,
) -> Div {
    let border_selected = cx.theme().colors().border_selected;
    let success = Color::Success.color(cx);
    let marker = div()
        .size(px(16.))
        .mt_0p5()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded_full()
        .map(|this| {
            if done {
                this.bg(success.opacity(0.12)).child(
                    Icon::new(IconName::Check)
                        .size(IconSize::XSmall)
                        .color(Color::Success),
                )
            } else if running {
                this.child(
                    Icon::new(IconName::LoadCircle)
                        .size(IconSize::Small)
                        .color(Color::Accent)
                        .with_rotate_animation(2),
                )
            } else {
                this.border(px(1.5)).border_color(border_selected)
            }
        });
    let progress_text = progress.map(|progress| {
        if progress.installing {
            t!("sidebar.prepare.installing").to_string()
        } else if progress.total > 0 {
            let mut text = t!(
                "sidebar.prepare.progress",
                downloaded = format_bytes(progress.downloaded.min(progress.total)),
                total = format_bytes(progress.total)
            )
            .to_string();
            if let Some(remaining) = progress.remaining {
                let minutes = remaining.as_secs().div_ceil(60).max(1);
                let remaining_text = if minutes == 1 {
                    t!("sidebar.prepare.remaining.one", minutes = minutes)
                } else {
                    t!("sidebar.prepare.remaining.other", minutes = minutes)
                };
                text.push_str(" · ");
                text.push_str(&remaining_text);
            }
            text
        } else {
            t!(
                "sidebar.prepare.downloaded",
                size = format_bytes(progress.downloaded)
            )
            .to_string()
        }
    });
    let fraction = progress.map(|progress| {
        if progress.installing {
            1.0
        } else if progress.total > 0 {
            progress.downloaded as f32 / progress.total as f32
        } else {
            0.0
        }
    });
    h_flex()
        .w_full()
        .gap_2p5()
        .items_start()
        .child(marker)
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .child(
                    Label::new(label)
                        .size(LabelSize::Small)
                        .weight(if running {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .color(if done || running {
                            Color::Default
                        } else {
                            Color::Placeholder
                        }),
                )
                .when_some(fraction, |this, fraction| {
                    this.child(progress_line(fraction, cx))
                })
                .when_some(progress_text, |this, text| {
                    this.child(Label::new(text).size(LabelSize::XSmall).color(Color::Muted))
                })
                .children(note),
        )
}

fn render_prepare_layout(
    title: SharedString,
    description: Option<SharedString>,
    steps: impl IntoIterator<Item = Div>,
    hint: SharedString,
    action: Option<AnyElement>,
    cx: &App,
) -> Div {
    v_flex()
        .flex_1()
        .min_h_0()
        .justify_center()
        .px_5()
        .py_6()
        .gap_5()
        .child(
            v_flex()
                .w_full()
                .gap_1()
                .child(
                    Label::new(title)
                        .size(LabelSize::Large)
                        .weight(FontWeight::SEMIBOLD),
                )
                .children(description.map(|description| {
                    Label::new(description)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                })),
        )
        .child(card(cx).gap(px(14.)).p_4().children(steps))
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .child(
                    div().flex_1().min_w_0().child(
                        Label::new(hint)
                            .size(LabelSize::XSmall)
                            .color(Color::Placeholder),
                    ),
                )
                .children(action),
        )
}

fn render_open_log_button(id: &'static str, cx: &App) -> Stateful<Div> {
    secondary_button(
        id,
        Some((IconName::FileTextOutlined, Color::Muted)),
        t!("sidebar.devices.open_log"),
        true,
        cx,
    )
    .on_click(|_, window, cx| {
        window.dispatch_action(Box::new(workspace::OpenLog), cx);
    })
}

/// The device picker of the devices panel: which device is shown, on what OS, and whether it
/// is up, with the list of devices behind it.
fn render_device_picker(
    id: &'static str,
    aria_label: SharedString,
    summary: Option<DevicePickerSummary>,
    placeholder: SharedString,
    menu: Entity<ContextMenu>,
    disabled: bool,
    cx: &App,
) -> impl IntoElement {
    let colors = cx.theme().colors();
    let handle = PopoverMenuHandle::default();
    let expanded = handle.is_deployed();
    let hover_fill = colors.ghost_element_hover;

    let trigger = ButtonLike::new(id)
        .style(ButtonStyle::Transparent)
        .size(ButtonSize::None)
        .height(DynamicSpacing::Base28.px(cx).into())
        .full_width()
        .disabled(disabled)
        .aria_role(Role::ComboBox)
        .aria_label(aria_label)
        .aria_expanded(expanded)
        .child(
            h_flex()
                .size_full()
                .min_w_0()
                .px(DynamicSpacing::Base10.px(cx))
                .gap(DynamicSpacing::Base08.px(cx))
                .rounded(Radius::Md.rems())
                .border_1()
                .border_color(colors.border_selected)
                .bg(colors.element_background)
                .when(!disabled, |this| {
                    this.group_hover("", |style| style.bg(hover_fill))
                })
                .child(
                    Icon::new(IconName::Smartphone)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .map(|this| match summary {
                    Some(summary) => this
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(DynamicSpacing::Base08.px(cx))
                                .child(
                                    Label::new(summary.name)
                                        .weight(FontWeight::MEDIUM)
                                        .truncate(),
                                )
                                .when_some(summary.os_version, |this, os_version| {
                                    this.child(
                                        Label::new(os_version)
                                            .size(LabelSize::Small)
                                            .color(Color::Placeholder)
                                            .single_line(),
                                    )
                                }),
                        )
                        .when_some(summary.status, |this, status| {
                            this.child(render_device_status_chip(status, cx))
                        }),
                    None => this.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(placeholder).color(Color::Muted).truncate()),
                    ),
                })
                .child(
                    Icon::new(IconName::ChevronDown)
                        .size(IconSize::Small)
                        .color(Color::Placeholder),
                ),
        );

    let menu_for_open = menu.clone();
    PopoverMenu::new((ElementId::from(id), "popover"))
        .full_width(true)
        .with_handle(handle)
        .on_open(Rc::new(move |window, cx| {
            menu_for_open.update(cx, |menu, cx| {
                menu.select_toggled_or_first(window, cx);
            });
        }))
        .menu(move |_window, _cx| Some(menu.clone()))
        .trigger(trigger)
}

#[derive(Clone, Copy)]
enum NewEntryTarget {
    LastCreatedKind,
    Terminal,
}

#[derive(Default, Serialize, Deserialize)]
struct SerializedSidebar {
    #[serde(default)]
    width: Option<f32>,
    /// Whether `width` came from the user dragging the divider.
    ///
    /// Legacy state recorded every width without this flag. A width other than
    /// the old default of 300 pixels still identifies a manual resize. Only
    /// that ambiguous default falls back to `agent.threads_sidebar.default_width`.
    #[serde(default)]
    width_set_by_user: bool,
    #[serde(default)]
    active_view: SerializedSidebarView,
    #[serde(default)]
    pinned_agents: Vec<agents_section::AgentFilter>,
    #[serde(default)]
    agents_section_collapsed: bool,
    #[serde(default)]
    flows_section_collapsed: bool,
    #[serde(default)]
    hidden_device_tabs: Vec<DeviceInstanceKind>,
}

#[derive(Debug, Default)]
enum SidebarView {
    #[default]
    ThreadList,
    Archive(Entity<ThreadsArchiveView>),
    Devices,
}

enum ArchiveWorktreeOutcome {
    Success,
    Cancelled,
}

#[derive(Clone, Debug)]
enum ActiveEntry {
    Thread {
        thread_id: agent_ui::ThreadId,
        /// Stable remote identifier, used for matching when thread_id
        /// differs (e.g. after cross-window activation creates a new
        /// local ThreadId).
        session_id: Option<acp::SessionId>,
        workspace: Entity<Workspace>,
    },
    Terminal {
        terminal_id: TerminalId,
        workspace: Entity<Workspace>,
    },
}

impl ActiveEntry {
    fn workspace(&self) -> &Entity<Workspace> {
        match self {
            ActiveEntry::Thread { workspace, .. } | ActiveEntry::Terminal { workspace, .. } => {
                workspace
            }
        }
    }

    fn is_active_thread(&self, thread_id: &agent_ui::ThreadId) -> bool {
        matches!(self, ActiveEntry::Thread { thread_id: active_thread_id, .. } if active_thread_id == thread_id)
    }

    fn is_active_terminal(&self, terminal_id: TerminalId) -> bool {
        matches!(self, ActiveEntry::Terminal { terminal_id: active_terminal_id, .. } if *active_terminal_id == terminal_id)
    }

    fn matches_entry(&self, entry: &ListEntry) -> bool {
        match (self, entry) {
            (
                ActiveEntry::Thread {
                    thread_id,
                    session_id,
                    ..
                },
                ListEntry::Thread(thread),
            ) => {
                *thread_id == thread.metadata.thread_id
                    || session_id
                        .as_ref()
                        .zip(thread.metadata.session_id.as_ref())
                        .is_some_and(|(a, b)| a == b)
            }
            (ActiveEntry::Terminal { terminal_id, .. }, ListEntry::Terminal(terminal)) => {
                *terminal_id == terminal.metadata.terminal_id
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
struct ActiveThreadInfo {
    session_id: acp::SessionId,
    title: SharedString,
    status: AgentThreadStatus,
    icon: IconName,
    icon_from_external_svg: Option<SharedString>,
    is_background: bool,
    is_title_generating: bool,
    diff_stats: DiffStats,
}

#[derive(Clone)]
enum ThreadEntryWorkspace {
    Open(Entity<Workspace>),
    Closed {
        /// The paths this entry uses (may point to linked worktrees).
        folder_paths: PathList,
        /// The project group this entry belongs to.
        project_group_key: ProjectGroupKey,
    },
}

/// If the title begins with a decorative prefix (such as a leading emoji,
/// spinner glyph, or symbol the agent prefixed the title with), splits that
/// prefix off so a single representative glyph can be displayed in place of the
/// entry's icon.
fn split_leading_icon_char(
    title: &SharedString,
    highlight_positions: &[usize],
) -> Option<(SharedString, SharedString, Vec<usize>)> {
    let prefix = terminal_title_prefix(title)?;
    let icon_char = pick_icon_glyph(prefix)?;

    let stripped_len = prefix.len();
    let trimmed_title = &title[stripped_len..];
    if trimmed_title.is_empty() {
        return None;
    }

    let adjusted_positions = highlight_positions
        .iter()
        .filter(|&&position| position >= stripped_len)
        .map(|&position| position - stripped_len)
        .collect();

    Some((
        icon_char,
        trimmed_title.to_string().into(),
        adjusted_positions,
    ))
}

/// Picks a single glyph to render as the icon from a detected title prefix.
///
/// We only ever show one glyph, so this makes a best effort to choose a
/// meaningful one by glancing at the leading characters of the prefix:
/// runs of `.` are condensed into a single ellipsis, surrounding ASCII brackets
/// are stripped (so `[!]` yields `!`), and a leading run of the same character
/// is collapsed (so `>>>` yields `>`). The result is the first grapheme cluster
/// of whatever remains, keeping multi-codepoint emoji intact.
fn pick_icon_glyph(prefix: &str) -> Option<SharedString> {
    let prefix = prefix.trim();
    if prefix.is_empty() {
        return None;
    }

    // Strip a single pair of surrounding ASCII brackets, e.g. `[!]` -> `!`.
    let unwrapped = match prefix.chars().next() {
        Some('[') => prefix.strip_prefix('[').and_then(|s| s.strip_suffix(']')),
        Some('(') => prefix.strip_prefix('(').and_then(|s| s.strip_suffix(')')),
        Some('{') => prefix.strip_prefix('{').and_then(|s| s.strip_suffix('}')),
        Some('<') => prefix.strip_prefix('<').and_then(|s| s.strip_suffix('>')),
        _ => None,
    };
    let prefix = unwrapped
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(prefix);

    // Condense a leading run of dots (`...`) into a single ellipsis.
    if prefix.starts_with("..") {
        return Some("\u{2026}".into());
    }

    // Take the first grapheme cluster so multi-codepoint emoji stay intact.
    let first_grapheme = prefix.graphemes(true).next()?;
    if first_grapheme.trim().is_empty() {
        return None;
    }

    Some(first_grapheme.to_string().into())
}

fn draft_display_label_for_thread_metadata(
    metadata: &ThreadMetadata,
    workspace: &ThreadEntryWorkspace,
    cx: &App,
) -> Option<(SharedString, DraftKind)> {
    let workspace = match workspace {
        ThreadEntryWorkspace::Open(workspace) => Some(workspace),
        ThreadEntryWorkspace::Closed { .. } => None,
    };

    if let Some(label) =
        agent_ui::draft_prompt_store::display_label_for_draft(workspace, metadata.thread_id, cx)
    {
        return Some((label, DraftKind::WithContent));
    }

    let placeholder = agent_ui::draft_prompt_store::empty_draft_placeholder_label(
        workspace,
        &metadata.agent_id,
        cx,
    );
    Some((placeholder, DraftKind::Empty))
}

fn thread_metadata_would_render_sidebar_row(
    metadata: &ThreadMetadata,
    workspace: &ThreadEntryWorkspace,
    cx: &App,
) -> bool {
    if !metadata.is_draft() {
        return true;
    }

    draft_display_label_for_thread_metadata(metadata, workspace, cx).is_some()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DraftKind {
    WithContent,
    Empty,
}

#[derive(Clone)]
struct ThreadEntry {
    metadata: ThreadMetadata,
    icon: IconName,
    icon_from_external_svg: Option<SharedString>,
    status: AgentThreadStatus,
    workspace: ThreadEntryWorkspace,
    is_live: bool,
    is_background: bool,
    is_title_generating: bool,
    draft: Option<DraftKind>,
    highlight_positions: Vec<usize>,
    worktrees: Vec<ThreadItemWorktreeInfo>,
    diff_stats: DiffStats,
}

#[derive(Clone)]
struct TerminalEntry {
    metadata: TerminalThreadMetadata,
    workspace: ThreadEntryWorkspace,
    worktrees: Vec<ThreadItemWorktreeInfo>,
    has_notification: bool,
    highlight_positions: Vec<usize>,
}

impl ThreadEntry {
    /// Updates this thread entry with active thread information.
    ///
    /// The existing [`ThreadEntry`] was likely deserialized from the database
    /// but if we have a correspond thread already loaded we want to apply the
    /// live information.
    fn apply_active_info(&mut self, info: &ActiveThreadInfo) {
        self.metadata.title = Some(info.title.clone());
        self.status = info.status;
        self.icon = info.icon;
        self.icon_from_external_svg = info.icon_from_external_svg.clone();
        self.is_live = true;
        self.is_background = info.is_background;
        self.is_title_generating = info.is_title_generating;
        self.diff_stats = info.diff_stats;
    }
}

#[derive(Clone)]
enum ListEntry {
    ProjectHeader {
        key: ProjectGroupKey,
        label: SharedString,
        highlight_positions: Vec<usize>,
        has_running_threads: bool,
        waiting_thread_count: usize,
        has_notifications: bool,
        is_active: bool,
        has_threads: bool,
    },
    Thread(Arc<ThreadEntry>),
    Terminal(TerminalEntry),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenameTarget {
    Thread(ThreadId),
    Terminal(TerminalId),
}

impl RenameTarget {
    fn from_entry(entry: &ListEntry) -> Option<(Self, SharedString)> {
        match entry {
            ListEntry::Thread(thread) => Some((
                Self::Thread(thread.metadata.thread_id),
                thread.metadata.display_title(),
            )),
            ListEntry::Terminal(terminal) => Some((
                Self::Terminal(terminal.metadata.terminal_id),
                terminal.metadata.editable_title(),
            )),
            ListEntry::ProjectHeader { .. } => None,
        }
    }
}

#[derive(Clone)]
enum ActivatableEntry {
    Thread {
        metadata: ThreadMetadata,
    },
    Terminal {
        metadata: TerminalThreadMetadata,
        workspace: ThreadEntryWorkspace,
    },
}

impl ActivatableEntry {
    fn from_list_entry(entry: &ListEntry) -> Option<Self> {
        match entry {
            ListEntry::Thread(thread) => Some(Self::Thread {
                metadata: thread.metadata.clone(),
            }),
            ListEntry::Terminal(terminal) => Some(Self::Terminal {
                metadata: terminal.metadata.clone(),
                workspace: terminal.workspace.clone(),
            }),
            ListEntry::ProjectHeader { .. } => None,
        }
    }
}

#[cfg(test)]
impl ListEntry {
    fn session_id(&self) -> Option<&acp::SessionId> {
        match self {
            ListEntry::Thread(thread_entry) => thread_entry.metadata.session_id.as_ref(),
            ListEntry::Terminal(_) | ListEntry::ProjectHeader { .. } => None,
        }
    }

    fn reachable_workspaces<'a>(
        &'a self,
        multi_workspace: &'a workspace::MultiWorkspace,
        cx: &'a App,
    ) -> Vec<Entity<Workspace>> {
        match self {
            ListEntry::Thread(thread) => match &thread.workspace {
                ThreadEntryWorkspace::Open(ws) => vec![ws.clone()],
                ThreadEntryWorkspace::Closed { .. } => Vec::new(),
            },
            ListEntry::Terminal(terminal) => match &terminal.workspace {
                ThreadEntryWorkspace::Open(workspace) => vec![workspace.clone()],
                ThreadEntryWorkspace::Closed { .. } => Vec::new(),
            },
            ListEntry::ProjectHeader { key, .. } => multi_workspace
                .workspaces_for_project_group(key, cx)
                .cloned()
                .collect(),
        }
    }
}

impl From<ThreadEntry> for ListEntry {
    fn from(thread: ThreadEntry) -> Self {
        ListEntry::Thread(Arc::new(thread))
    }
}

impl From<TerminalEntry> for ListEntry {
    fn from(terminal: TerminalEntry) -> Self {
        ListEntry::Terminal(terminal)
    }
}

#[derive(Default)]
struct SidebarContents {
    entries: Vec<ListEntry>,
    notified_threads: HashSet<agent_ui::ThreadId>,
    notified_terminals: HashSet<TerminalId>,
    project_header_indices: Vec<usize>,
    has_open_projects: bool,
}

/// Identity-and-layout key for a [`ListEntry`] used to preserve measured list items
/// across rebuilds. Equal shapes must render to the same height; add any new
/// height-affecting state here.
#[derive(Debug, PartialEq, Eq)]
enum EntryShape {
    ProjectHeader {
        key: ProjectGroupKey,
        // Toggles the "No threads yet" empty-state row when not collapsed.
        has_threads: bool,
        // Determines whether the "No threads yet" row is rendered (only shown when
        // `!is_collapsed && !has_threads`).
        is_collapsed: bool,
    },
    Thread(ThreadId),
    Terminal(TerminalId),
}

impl SidebarContents {
    fn is_thread_notified(&self, thread_id: &agent_ui::ThreadId) -> bool {
        self.notified_threads.contains(thread_id)
    }

    fn is_terminal_notified(&self, terminal_id: TerminalId) -> bool {
        self.notified_terminals.contains(&terminal_id)
    }
}

// TODO: The mapping from workspace root paths to git repositories needs a
// unified approach across the codebase: this function, `AgentPanel::classify_worktrees`,
// thread persistence (which PathList is saved to the database), and thread
// querying (which PathList is used to read threads back). All of these need
// to agree on how repos are resolved for a given workspace, especially in
// multi-root and nested-repo configurations.
fn root_repository_snapshots(
    workspace: &Entity<Workspace>,
    cx: &App,
) -> impl Iterator<Item = project::git_store::RepositorySnapshot> {
    let path_list = workspace_path_list(workspace, cx);
    let project = workspace.read(cx).project().read(cx);
    project.repositories(cx).values().filter_map(move |repo| {
        let snapshot = repo.read(cx).snapshot();
        let is_root = path_list
            .paths()
            .iter()
            .any(|p| p.as_path() == snapshot.work_directory_abs_path.as_ref());
        is_root.then_some(snapshot)
    })
}

fn workspace_path_list(workspace: &Entity<Workspace>, cx: &App) -> PathList {
    PathList::new(&workspace.read(cx).root_paths(cx))
}

fn find_workspace_for_thread(
    multi_workspace: &MultiWorkspace,
    thread: &ThreadMetadata,
    cx: &App,
) -> Option<Entity<Workspace>> {
    multi_workspace
        .workspaces()
        .find(|workspace| {
            if workspace_path_list(workspace, cx) != *thread.folder_paths() {
                return false;
            }

            thread.matches_remote_connection(
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .remote_connection_options(cx),
            )
        })
        .cloned()
}

fn linked_worktree_path_lists_for_workspaces(
    workspaces: &[Entity<Workspace>],
    cx: &App,
) -> Vec<PathList> {
    let mut linked_worktree_paths = Vec::new();
    for workspace in workspaces {
        if workspace.read(cx).visible_worktrees(cx).count() != 1 {
            continue;
        }
        for snapshot in root_repository_snapshots(workspace, cx) {
            linked_worktree_paths.extend(
                snapshot.linked_worktrees().iter().map(|linked_worktree| {
                    PathList::new(std::slice::from_ref(&linked_worktree.path))
                }),
            );
        }
    }

    linked_worktree_paths.sort_by(|a, b| a.paths()[0].cmp(&b.paths()[0]));
    linked_worktree_paths
}

fn workspace_has_terminal_metadata_except(
    workspace: &Entity<Workspace>,
    except_terminal_id: Option<TerminalId>,
    cx: &App,
) -> bool {
    let Some(store) = TerminalThreadMetadataStore::try_global(cx) else {
        return false;
    };
    let path_list = workspace_path_list(workspace, cx);
    let remote_connection = workspace
        .read(cx)
        .project()
        .read(cx)
        .remote_connection_options(cx);
    store
        .read(cx)
        .entries_for_path(&path_list, remote_connection)
        .any(|terminal| except_terminal_id != Some(terminal.terminal_id))
}

fn legacy_delta_main_paths(worktree_paths: &WorktreePaths) -> Option<PathList> {
    let legacy_main_path = |main_path: &PathBuf, folder_path: &PathBuf| {
        let clone = worktree_paths.delta_clone(folder_path)?;
        let legacy_main_path =
            project::repo_identity_path(&clone.path, util::paths::PathStyle::local());
        (legacy_main_path != main_path.as_path()).then(|| legacy_main_path.to_path_buf())
    };
    worktree_paths
        .ordered_pairs()
        .any(|(main_path, folder_path)| legacy_main_path(main_path, folder_path).is_some())
        .then(|| {
            PathList::new(
                &worktree_paths
                    .ordered_pairs()
                    .map(|(main_path, folder_path)| {
                        legacy_main_path(main_path, folder_path)
                            .unwrap_or_else(|| main_path.clone())
                    })
                    .collect::<Vec<_>>(),
            )
        })
}

fn regroup_unused_legacy_delta_project_groups(
    multi_workspace: &Entity<MultiWorkspace>,
    cx: &mut App,
) {
    let thread_store = ThreadMetadataStore::global(cx);
    let terminal_store = TerminalThreadMetadataStore::global(cx);
    // Before both stores load, every legacy header looks unused and would be replaced.
    if !thread_store.read(cx).is_loaded() || !terminal_store.read(cx).is_loaded() {
        return;
    }
    let regrouped = {
        let multi_workspace = multi_workspace.read(cx);
        let thread_store = thread_store.read(cx);
        let terminal_store = terminal_store.read(cx);
        let unused_keys = multi_workspace
            .project_group_keys()
            .into_iter()
            .filter(|key| {
                key.host().is_none()
                    && multi_workspace
                        .workspaces_for_project_group(key, cx)
                        .next()
                        .is_none()
                    && thread_store
                        .entries_for_main_worktree_path(key.path_list(), None)
                        .next()
                        .is_none()
                    && terminal_store
                        .entries_for_main_worktree_path(key.path_list(), None)
                        .next()
                        .is_none()
            })
            .collect::<Vec<_>>();
        if unused_keys.is_empty() {
            return;
        }
        let mut group_paths_by_legacy_paths = HashMap::<PathList, Vec<PathList>>::default();
        let saved_paths = thread_store
            .entries()
            .filter(|thread| thread.remote_connection.is_none() && !thread.archived)
            .map(|thread| &thread.worktree_paths)
            .chain(
                terminal_store
                    .entries()
                    .filter(|terminal| terminal.remote_connection.is_none())
                    .map(|terminal| &terminal.worktree_paths),
            )
            .filter_map(|worktree_paths| {
                Some((
                    legacy_delta_main_paths(worktree_paths)?,
                    worktree_paths.main_worktree_path_list().clone(),
                ))
            });
        let open_paths = multi_workspace
            .workspaces()
            .filter(|workspace| workspace.read(cx).project().read(cx).is_local())
            .map(|workspace| {
                (
                    git_project_group_key(workspace, cx).path_list().clone(),
                    workspace.read(cx).project_group_key(cx).path_list().clone(),
                )
            })
            .filter(|(git_paths, group_paths)| git_paths != group_paths);
        for (legacy_paths, group_paths) in saved_paths.chain(open_paths) {
            let group_paths_for_legacy_paths =
                group_paths_by_legacy_paths.entry(legacy_paths).or_default();
            if !group_paths_for_legacy_paths.contains(&group_paths) {
                group_paths_for_legacy_paths.push(group_paths);
            }
        }
        unused_keys
            .into_iter()
            .filter_map(|key| {
                let group_paths = group_paths_by_legacy_paths.get(key.path_list())?;
                let mut group_keys = group_paths
                    .iter()
                    .map(|group_paths| ProjectGroupKey::new(None, group_paths.clone()))
                    .collect::<Vec<_>>();
                group_keys.sort_by(|a, b| a.path_list().paths().cmp(b.path_list().paths()));
                Some((key, group_keys))
            })
            .collect::<Vec<_>>()
    };
    if regrouped.is_empty() {
        return;
    }
    multi_workspace.update(cx, |multi_workspace, cx| {
        for (legacy_key, group_keys) in regrouped {
            multi_workspace.replace_project_group(&legacy_key, group_keys, cx);
        }
    });
}

fn git_project_group_key(workspace: &Entity<Workspace>, cx: &App) -> ProjectGroupKey {
    let project = workspace.read(cx).project().read(cx);
    ProjectGroupKey::from_worktree_paths(
        &project.git_worktree_paths(cx),
        project.remote_connection_options(cx).cloned(),
    )
}

fn worktree_creation_base_workspaces(
    project_group_key: &ProjectGroupKey,
    active_workspace: Option<&Entity<Workspace>>,
    open_workspaces: &[Entity<Workspace>],
    cx: &App,
) -> Vec<(Entity<Workspace>, bool)> {
    let mut git_project_group_keys = Vec::new();
    let mut base_workspaces = Vec::new();
    if let Some(active_workspace) =
        active_workspace.filter(|workspace| open_workspaces.contains(workspace))
    {
        git_project_group_keys.push(git_project_group_key(active_workspace, cx));
        base_workspaces.push(active_workspace.clone());
    } else {
        for workspace in open_workspaces {
            let git_project_group_key = git_project_group_key(workspace, cx);
            if !git_project_group_keys.contains(&git_project_group_key) {
                git_project_group_keys.push(git_project_group_key);
                base_workspaces.push(workspace.clone());
            }
        }
    }
    let names_every_base_workspace = base_workspaces.len() > 1;
    base_workspaces
        .into_iter()
        .zip(git_project_group_keys)
        .map(|(base_workspace, git_project_group_key)| {
            let is_named =
                names_every_base_workspace || git_project_group_key != *project_group_key;
            (base_workspace, is_named)
        })
        .collect()
}

fn root_paths_tooltip(root_paths: impl IntoIterator<Item = impl AsRef<Path>>) -> SharedString {
    root_paths
        .into_iter()
        .map(|root_path| root_path.as_ref().compact().to_string_lossy().into_owned())
        .join("\n")
        .into()
}

// Enter runs an entry's handler while the menu is being updated, so dismissing it directly would panic.
fn defer_menu_dismissal(menu: &WeakEntity<ContextMenu>, window: &mut Window, cx: &mut App) {
    let menu = menu.clone();
    window.defer(cx, move |_, cx| {
        menu.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    });
}

fn worktree_picker_workspace(
    multi_workspace: &MultiWorkspace,
    project_group_key: &ProjectGroupKey,
    cx: &App,
) -> Option<Entity<Workspace>> {
    if !ProjectSettings::get_global(cx).git.enabled.status {
        return None;
    }
    let has_worktree_picker = |workspace: &Entity<Workspace>| {
        let project = workspace.read(cx).project().read(cx);
        !project.is_via_collab()
            && !project.is_disconnected(cx)
            && project.active_repository(cx).is_some()
    };
    multi_workspace
        .last_active_workspace_for_group(project_group_key, cx)
        .filter(&has_worktree_picker)
        .or_else(|| {
            multi_workspace
                .workspaces_for_project_group(project_group_key, cx)
                .find(|workspace| has_worktree_picker(workspace))
                .cloned()
        })
}

fn open_worktree_picker(
    multi_workspace: &WeakEntity<MultiWorkspace>,
    project_group_key: &ProjectGroupKey,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(multi_workspace) = multi_workspace.upgrade() else {
        return;
    };
    let Some(workspace) =
        worktree_picker_workspace(multi_workspace.read(cx), project_group_key, cx)
    else {
        return;
    };
    multi_workspace.update(cx, |multi_workspace, cx| {
        if multi_workspace.workspace() != &workspace {
            multi_workspace.activate(workspace.clone(), None, window, cx);
        }
    });
    workspace.update(cx, |workspace, cx| {
        if workspace.active_modal::<WorktreePicker>(cx).is_some() {
            workspace.hide_modal(window, cx);
        }
        let project = workspace.project().clone();
        let workspace_handle = workspace.weak_handle();
        let focused_dock = workspace.focused_dock_position(window, cx);
        workspace.toggle_modal(window, cx, |window, cx| {
            WorktreePicker::new_modal(project, workspace_handle, focused_dock, window, cx)
        });
    });
}

fn apply_worktree_label_mode(
    mut worktrees: Vec<ThreadItemWorktreeInfo>,
    mode: AgentThreadWorktreeLabel,
) -> Vec<ThreadItemWorktreeInfo> {
    match mode {
        AgentThreadWorktreeLabel::Both => {}
        AgentThreadWorktreeLabel::Worktree => {
            for wt in &mut worktrees {
                wt.branch_name = None;
            }
        }
        AgentThreadWorktreeLabel::Branch => {
            for wt in &mut worktrees {
                // Fall back to showing the worktree name when no branch is
                // known; an empty chip would be worse than a mismatched icon.
                if wt.branch_name.is_some() {
                    wt.worktree_name = None;
                }
            }
        }
    }
    worktrees
}

/// Shows a [`RemoteConnectionModal`] on the given workspace and establishes
/// an SSH connection. Suitable for passing to
/// [`MultiWorkspace::find_or_create_workspace`] as the `connect_remote`
/// argument.
fn connect_remote(
    modal_workspace: Entity<Workspace>,
    connection_options: RemoteConnectionOptions,
    window: &mut Window,
    cx: &mut Context<MultiWorkspace>,
) -> gpui::Task<anyhow::Result<Option<Entity<remote::RemoteClient>>>> {
    remote_connection::connect_with_modal(&modal_workspace, connection_options, window, cx)
}

// Per-project-group cache of the remote default branch, used to populate the
// "Create New Worktree" submenu without doing git I/O while the menu is open.
enum DefaultBranchCache {
    Pending,
    Resolved(Option<RemoteBranchName>),
}

// Mirrors the behavior of the worktree picker's "Create new worktree" entries.
fn create_worktree_in_workspace(
    workspace: &Entity<Workspace>,
    branch_target: NewWorktreeBranchTarget,
    window: &mut Window,
    cx: &mut App,
) {
    workspace.update(cx, |workspace, cx| {
        let focused_dock = workspace.focused_dock_position(window, cx);
        git_ui_core::worktree_service::handle_create_worktree(
            workspace,
            &CreateWorktree {
                worktree_name: None,
                branch_target,
            },
            window,
            focused_dock,
            cx,
        );
    });
}

/// The sidebar re-derives its entire entry list from scratch on every
/// change via `update_entries` → `rebuild_contents`. Avoid adding
/// incremental or inter-event coordination state — if something can
/// be computed from the current world state, compute it in the rebuild.
pub struct Sidebar {
    multi_workspace: WeakEntity<MultiWorkspace>,
    /// Shows only the threads of one agent; set from the AGENTES section.
    agent_filter: Option<agents_section::AgentFilter>,
    agents_section_collapsed: bool,
    flows_section_collapsed: bool,
    flows_section_show_all: bool,
    /// Runs in the ESTEIRAS section showing their step threads, by run id.
    expanded_flow_runs: std::collections::HashSet<String>,
    pinned_agents: Vec<agents_section::AgentFilter>,
    task_agents: agents_section::LoadedTaskAgents,
    width: Pixels,
    /// Whether `width` came from the user rather than from
    /// `agent.threads_sidebar.default_width`. Only a user-chosen width is persisted, so
    /// that changing the setting is not overridden by a width the user never
    /// picked. Serialization runs on many triggers besides resizing.
    width_set_by_user: bool,
    focus_handle: FocusHandle,
    filter_editor: Entity<Editor>,
    rename_editor: Entity<Editor>,
    list_state: ListState,
    contents: SidebarContents,
    /// The index of the list item that currently has the keyboard focus
    ///
    /// Note: This is NOT the same as the active item.
    selection: Option<usize>,
    /// Tracks which sidebar entry is currently active (highlighted).
    active_entry: Option<ActiveEntry>,
    hovered_thread_index: Option<usize>,
    rename_target: Option<RenameTarget>,
    /// Threads in the database-backed regeneration path need their own loading
    /// state because they do not have a live `agent::Thread` to report it.
    regenerating_titles: HashSet<ThreadId>,
    /// Starting a rename must seed the current title into the title editor,
    /// so this prevents that BufferEdited event from being interpreted as user input.
    suppress_next_rename_edit: bool,

    /// Updated only in response to explicit user actions (clicking a
    /// thread, confirming in the thread switcher, etc.) — never from
    /// background data changes. Used to sort the thread switcher popup.
    thread_last_accessed: HashMap<ThreadId, DateTime<Utc>>,
    terminal_last_accessed: HashMap<TerminalId, DateTime<Utc>>,
    thread_switcher: Option<Entity<ThreadSwitcher>>,
    _thread_switcher_subscriptions: Vec<gpui::Subscription>,
    pending_thread_activation: Option<agent_ui::ThreadId>,
    /// Persists live thread statuses across rebuilds so that Running→Completed
    /// transitions can be detected even when the group is collapsed (and
    /// thread entries are not present in the list).
    live_thread_statuses: HashMap<acp::SessionId, (AgentThreadStatus, ThreadId)>,
    /// Remembers whether each draft last rendered as empty or with content so
    /// that when a draft that was empty gains content again, we refresh
    /// its interaction time.
    draft_kinds: HashMap<ThreadId, DraftKind>,
    view: SidebarView,
    devices_only: bool,
    device_platform: DevicePlatform,
    /// Instances opened with the header's + button, laid out to the right of this one. Only
    /// the sidebar registered as the Devices panel holds them. Each is a devices-only sidebar
    /// with its own device state, which is what lets a simulator and an emulator run side by
    /// side.
    device_instances: Vec<Entity<Sidebar>>,
    /// Points an instance opened with the + button back at the panel that lays it out.
    device_instance_host: Option<WeakEntity<Sidebar>>,
    /// Whether the panel's own instance was closed while other instances stayed open.
    own_device_instance_closed: bool,
    /// Whether this instance shares the panel with others, and so draws its own card and
    /// can be closed on its own.
    device_instance_split: bool,
    add_device_instance_menu_handle: PopoverMenuHandle<ContextMenu>,
    android_sdk_manager: Option<Entity<AndroidSdkManager>>,
    /// Created the first time the iOS tab renders; owns simulator management (boards A–J),
    /// while showing the simulator stays with this panel.
    ios_simulator_manager: Option<Entity<IosSimulatorManager>>,
    /// Kept apart from `_subscriptions`, which switching views clears.
    ios_simulator_subscriptions: Vec<gpui::Subscription>,
    android_screen_bounds: Option<Bounds<Pixels>>,
    android_pointer_down: Option<AndroidPointerDown>,
    /// Focus for the emulator screen. Held separately from the sidebar's own
    /// handle so that keystrokes can be forwarded to the emulator only while
    /// the screen itself is focused.
    android_screen_focus: FocusHandle,
    android_current_rendered_frame: Option<Arc<gpui::RenderImage>>,
    android_previous_rendered_frame: Option<Arc<gpui::RenderImage>>,
    ios_devices: Vec<IosSimulatorDevice>,
    ios_simulator_started: bool,
    selected_ios_device_udid: Option<String>,
    ios_native_subview_id: Option<u64>,
    ios_native_subview_udid: Option<String>,
    ios_native_subview_hidden: bool,
    /// Bumped by every hide, so a sync deferred by a frame drawn before the hide does not
    /// put the simulator back on screen after the panel is gone.
    ios_view_hide_epoch: u64,
    observed_devices_dock: Option<gpui::EntityId>,
    devices_dock_subscription: Option<gpui::Subscription>,
    ios_simulator_bounds: Option<Bounds<Pixels>>,
    ios_simulator_error: Option<SharedString>,
    ios_failed_device_udid: Option<String>,
    ios_device_discovery_task: Option<Task<()>>,
    /// What the simulator pane is waiting on while
    /// `ios_device_discovery_task` runs, so the spinner can say whether it is
    /// listing devices or booting one.
    ios_busy_message: Option<SharedString>,
    ios_pasteboard_sync_task: Option<Task<()>>,
    /// Waits for a simulator that stopped under the dock to boot again, from the dock's
    /// retry, the agent, a terminal or Xcode.
    ios_reboot_watch_task: Option<Task<()>>,
    ios_pasteboard_sync_udid: Option<String>,
    device_settings_menu_handle: PopoverMenuHandle<ContextMenu>,
    /// Prefills the location modal with whatever was applied last.
    device_location: Option<DeviceLocation>,
    /// Whether the device is currently forced to draw its own on-screen keyboard.
    device_software_keyboard_visible: bool,
    /// Last appearance read from or applied to the device; reread whenever the settings menu
    /// opens, since the device's own Settings app can change it too.
    device_dark_appearance: bool,
    /// Platform tabs removed from this instance's header. Never holds every kind, so the
    /// header always keeps one tab.
    hidden_device_tabs: Vec<DeviceInstanceKind>,
    /// The platform tab under the pointer, which is the only one showing its remove button.
    hovered_device_tab: Option<DeviceInstanceKind>,
    restoring_tasks: HashMap<agent_ui::ThreadId, Task<()>>,
    recent_projects_popover_handle: PopoverMenuHandle<SidebarRecentProjects>,
    project_selector_popover_handle: PopoverMenuHandle<RecentProjects>,
    project_header_menu_handles: HashMap<usize, PopoverMenuHandle<ContextMenu>>,
    project_header_new_thread_menu_handles: HashMap<usize, PopoverMenuHandle<ContextMenu>>,
    worktree_default_branches: HashMap<ProjectGroupKey, DefaultBranchCache>,
    observing_notes: bool,
    _subscriptions: Vec<gpui::Subscription>,
    _draft_editor_observations: Vec<gpui::Subscription>,
    update_task: Option<Task<()>>,
    /// For the thread import banners, if there is just one we show "Import
    /// Threads" but if we are showing both the external agents and other
    /// channels import banners then we change the text to disambiguate the
    /// buttons. This field tracks whether we were using verbose labels so they
    /// can stay stable after dismissing one of the banners.
    import_banners_use_verbose_labels: Option<bool>,
    /// Display names of other release channels that have threads available to
    /// import.
    cross_channel_import_channels: Vec<SharedString>,
}

impl Sidebar {
    pub fn new(
        multi_workspace: Entity<MultiWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        cx.on_focus_in(&focus_handle, window, Self::focus_in)
            .detach();

        AgentThreadWorktreeLabelFlag::watch(cx);

        let mut previous_default_width =
            AgentSettings::get_global(cx).threads_sidebar.default_width;
        cx.observe_global::<SettingsStore>(move |this, cx| {
            let width = AgentSettings::get_global(cx).threads_sidebar.default_width;
            if previous_default_width != width {
                previous_default_width = width;
                this.set_width(None, cx);
                this.serialize(cx);
            }
        })
        .detach();

        let filter_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search threads…", window, cx);
            editor
        });
        let rename_editor = cx.new(|cx| Editor::single_line(window, cx));

        cx.subscribe_in(
            &multi_workspace,
            window,
            |this, _multi_workspace, event: &MultiWorkspaceEvent, window, cx| match event {
                MultiWorkspaceEvent::ActiveWorkspaceChanged { .. } => {
                    this.sync_active_entry_from_active_workspace(cx);
                    this.replace_archived_panel_thread(window, cx);
                    this.schedule_update_entries(false, cx);
                    this.observe_devices_dock(window, cx);
                }
                MultiWorkspaceEvent::WorkspaceAdded(workspace) => {
                    this.subscribe_to_workspace(workspace, window, cx);
                    this.schedule_update_entries(false, cx);
                }
                MultiWorkspaceEvent::WorkspaceRemoved(_)
                | MultiWorkspaceEvent::ProjectGroupsChanged => {
                    this.schedule_update_entries(false, cx);
                }
            },
        )
        .detach();

        cx.subscribe(&filter_editor, |this: &mut Self, _, event, cx| {
            if let editor::EditorEvent::BufferEdited = event {
                let query = this.filter_editor.read(cx).text(cx);
                if !query.is_empty() {
                    this.selection.take();
                }
                this.schedule_update_entries(!query.is_empty(), cx);
            }
        })
        .detach();

        cx.subscribe_in(
            &rename_editor,
            window,
            |this, title_editor, event, window, cx| {
                this.handle_rename_editor_event(title_editor, event, window, cx);
            },
        )
        .detach();

        cx.observe(&ThreadMetadataStore::global(cx), |this, _store, cx| {
            this.schedule_update_entries(false, cx);
        })
        .detach();

        cx.observe_global::<task_agents::TaskAgentsRevision>(|this, cx| {
            this.refresh_task_agents(cx);
        })
        .detach();
        Self::observe_flow_runs(cx).detach();

        cx.observe(
            &TerminalThreadMetadataStore::global(cx),
            |this, _store, cx| {
                this.schedule_update_entries(false, cx);
            },
        )
        .detach();

        let channels_with_threads = channels_with_threads(cx);
        cx.spawn(async move |this, cx| {
            let channels = channels_with_threads.await;
            this.update(cx, |this, cx| {
                this.cross_channel_import_channels = channels;
                cx.notify();
            })
            .ok();
        })
        .detach();

        let deferred_multi_workspace = multi_workspace.downgrade();
        cx.defer_in(window, move |this, window, cx| {
            if let Some(multi_workspace) = deferred_multi_workspace.upgrade() {
                let workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();
                for workspace in &workspaces {
                    this.subscribe_to_workspace(workspace, window, cx);
                }
            }
            this.schedule_update_entries(false, cx);
        });

        Self {
            multi_workspace: multi_workspace.downgrade(),
            agent_filter: None,
            agents_section_collapsed: false,
            flows_section_collapsed: false,
            flows_section_show_all: false,
            expanded_flow_runs: std::collections::HashSet::default(),
            pinned_agents: Vec::new(),
            task_agents: agents_section::LoadedTaskAgents::default(),
            width: AgentSettings::get_global(cx).threads_sidebar.default_width,
            width_set_by_user: false,
            focus_handle,
            filter_editor,
            rename_editor,
            list_state: ListState::new(0, gpui::ListAlignment::Top, px(1000.)),
            contents: SidebarContents::default(),
            selection: None,
            active_entry: None,
            hovered_thread_index: None,
            rename_target: None,
            regenerating_titles: HashSet::new(),
            suppress_next_rename_edit: false,

            thread_last_accessed: HashMap::new(),
            terminal_last_accessed: HashMap::new(),
            thread_switcher: None,
            _thread_switcher_subscriptions: Vec::new(),
            pending_thread_activation: None,
            live_thread_statuses: HashMap::new(),
            draft_kinds: HashMap::new(),
            view: SidebarView::default(),
            devices_only: false,
            device_platform: DevicePlatform::default(),
            device_instances: Vec::new(),
            device_instance_host: None,
            own_device_instance_closed: false,
            device_instance_split: false,
            add_device_instance_menu_handle: PopoverMenuHandle::default(),
            android_sdk_manager: None,
            ios_simulator_manager: None,
            ios_simulator_subscriptions: Vec::new(),
            android_screen_bounds: None,
            android_pointer_down: None,
            android_screen_focus: cx.focus_handle(),
            android_current_rendered_frame: None,
            android_previous_rendered_frame: None,
            ios_devices: Vec::new(),
            ios_simulator_started: false,
            selected_ios_device_udid: None,
            ios_native_subview_id: None,
            ios_native_subview_udid: None,
            ios_native_subview_hidden: false,
            ios_view_hide_epoch: 0,
            observed_devices_dock: None,
            devices_dock_subscription: None,
            ios_simulator_bounds: None,
            ios_simulator_error: None,
            ios_failed_device_udid: None,
            ios_device_discovery_task: None,
            ios_busy_message: None,
            ios_pasteboard_sync_task: None,
            ios_reboot_watch_task: None,
            ios_pasteboard_sync_udid: None,
            device_settings_menu_handle: PopoverMenuHandle::default(),
            device_location: None,
            device_software_keyboard_visible: false,
            device_dark_appearance: false,
            hidden_device_tabs: Vec::new(),
            hovered_device_tab: None,
            restoring_tasks: HashMap::new(),
            recent_projects_popover_handle: PopoverMenuHandle::default(),
            project_selector_popover_handle: PopoverMenuHandle::default(),
            project_header_menu_handles: HashMap::new(),
            project_header_new_thread_menu_handles: HashMap::new(),
            worktree_default_branches: HashMap::new(),
            observing_notes: false,
            _subscriptions: Vec::new(),
            _draft_editor_observations: Vec::new(),
            update_task: None,
            import_banners_use_verbose_labels: None,
            cross_channel_import_channels: Vec::new(),
        }
    }

    pub fn new_devices(
        multi_workspace: Entity<MultiWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut sidebar = Self::new(multi_workspace, window, cx);
        sidebar.width = px(420.0);
        sidebar.devices_only = true;
        sidebar.view = SidebarView::Devices;
        sidebar.observe_devices_dock(window, cx);
        device_toolkit::register_device_host(cx.weak_entity(), window.window_handle(), cx);
        // The focused instance is outlined, and moving focus between two instances fires no
        // focus event on the panel that lays them out, so both have to be told.
        let focus_handle = sidebar.focus_handle.clone();
        cx.on_focus_in(&focus_handle, window, |this, _window, cx| {
            this.notify_device_instance_host(cx);
        })
        .detach();
        cx.on_focus_out(&focus_handle, window, |this, _event, _window, cx| {
            this.notify_device_instance_host(cx);
        })
        .detach();
        sidebar
    }

    fn new_device_instance(
        multi_workspace: Entity<MultiWorkspace>,
        host: WeakEntity<Sidebar>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut sidebar = Self::new_devices(multi_workspace, window, cx);
        sidebar.device_instance_host = Some(host);
        sidebar.device_instance_split = true;
        sidebar
    }

    fn serialize(&mut self, cx: &mut Context<Self>) {
        cx.emit(workspace::SidebarEvent::SerializeNeeded);
    }

    fn is_group_collapsed(&self, key: &ProjectGroupKey, cx: &App) -> bool {
        self.multi_workspace
            .upgrade()
            .and_then(|mw| {
                mw.read(cx)
                    .group_state_by_key(key)
                    .map(|state| !state.expanded)
            })
            .unwrap_or(false)
    }

    fn set_group_expanded(&self, key: &ProjectGroupKey, expanded: bool, cx: &mut Context<Self>) {
        if let Some(mw) = self.multi_workspace.upgrade() {
            mw.update(cx, |mw, cx| {
                if let Some(state) = mw.group_state_by_key_mut(key) {
                    state.expanded = expanded;
                }
                mw.serialize(cx);
            });
        }
    }

    fn is_active_workspace(&self, workspace: &Entity<Workspace>, cx: &App) -> bool {
        self.multi_workspace
            .upgrade()
            .map_or(false, |mw| mw.read(cx).workspace() == workspace)
    }

    fn subscribe_to_workspace(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = workspace.read(cx).project().clone();
        if project.read(cx).is_via_collab() {
            return;
        }

        cx.subscribe_in(
            &project,
            window,
            |this, project, event, _window, cx| match event {
                ProjectEvent::WorktreeAdded(_)
                | ProjectEvent::WorktreeRemoved(_)
                | ProjectEvent::WorktreeOrderChanged => {
                    this.schedule_update_entries(false, cx);
                }
                ProjectEvent::WorktreePathsChanged { old_worktree_paths } => {
                    this.move_entry_paths(project, old_worktree_paths, cx);
                    this.schedule_update_entries(false, cx);
                }
                _ => {}
            },
        )
        .detach();

        let git_store = workspace.read(cx).project().read(cx).git_store().clone();
        cx.subscribe_in(
            &git_store,
            window,
            |this, _, event: &project::git_store::GitStoreEvent, _window, cx| {
                if matches!(
                    event,
                    project::git_store::GitStoreEvent::RepositoryUpdated(
                        _,
                        project::git_store::RepositoryEvent::GitWorktreeListChanged
                            | project::git_store::RepositoryEvent::HeadChanged,
                        _,
                    )
                ) {
                    this.schedule_update_entries(false, cx);
                }
            },
        )
        .detach();

        cx.subscribe_in(
            workspace,
            window,
            move |this, workspace, event: &workspace::Event, window, cx| {
                if let workspace::Event::PanelAdded(view) = event {
                    if let Ok(agent_panel) = view.clone().downcast::<AgentPanel>() {
                        this.subscribe_to_agent_panel(workspace, &agent_panel, window, cx);
                        this.schedule_update_entries(false, cx);
                    }
                }
            },
        )
        .detach();

        self.observe_docks(workspace, cx);

        if let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
            self.subscribe_to_agent_panel(workspace, &agent_panel, window, cx);
        }
    }

    fn move_entry_paths(
        &mut self,
        project: &Entity<project::Project>,
        old_paths: &WorktreePaths,
        cx: &mut Context<Self>,
    ) {
        if project.read(cx).is_via_collab() {
            return;
        }

        let new_paths = project.read(cx).worktree_paths(cx);
        let old_folder_paths = old_paths.folder_path_list().clone();

        let added_pairs: Vec<_> = new_paths
            .ordered_pairs()
            .filter(|(main, folder)| {
                !old_paths
                    .ordered_pairs()
                    .any(|(old_main, old_folder)| old_main == *main && old_folder == *folder)
                    || old_paths.delta_clone(folder) != new_paths.delta_clone(folder)
            })
            .map(|(main, folder)| {
                (
                    main.clone(),
                    folder.clone(),
                    new_paths.delta_clone(folder).cloned(),
                )
            })
            .collect();

        let new_folder_paths = new_paths.folder_path_list();
        let removed_folder_paths: Vec<PathBuf> = old_folder_paths
            .paths()
            .iter()
            .filter(|p| !new_folder_paths.paths().contains(p))
            .cloned()
            .collect();

        if added_pairs.is_empty() && removed_folder_paths.is_empty() {
            return;
        }

        let remote_connection = project.read(cx).remote_connection_options(cx).cloned();
        let apply_path_changes = |paths: &mut WorktreePaths| {
            for (main_path, folder_path, clone) in &added_pairs {
                paths.add_path(main_path, folder_path);
                paths.set_delta_clone(folder_path, clone.clone());
            }
            for path in &removed_folder_paths {
                paths.remove_folder_path(path);
            }
        };
        ThreadMetadataStore::global(cx).update(cx, |store, store_cx| {
            store.change_worktree_paths(
                &old_folder_paths,
                remote_connection.as_ref(),
                &apply_path_changes,
                store_cx,
            );
        });
        TerminalThreadMetadataStore::global(cx).update(cx, |store, store_cx| {
            store.change_worktree_paths(
                &old_folder_paths,
                remote_connection.as_ref(),
                &apply_path_changes,
                store_cx,
            );
        });
    }

    fn move_saved_entries_of_open_checkouts(
        &mut self,
        multi_workspace: &Entity<MultiWorkspace>,
        cx: &mut Context<Self>,
    ) {
        let projects = multi_workspace
            .read(cx)
            .workspaces()
            .map(|workspace| workspace.read(cx).project().clone())
            .collect::<Vec<_>>();
        for project in projects {
            let git_worktree_paths = project.read(cx).git_worktree_paths(cx);
            if git_worktree_paths != project.read(cx).worktree_paths(cx) {
                self.move_entry_paths(&project, &git_worktree_paths, cx);
            }
        }
    }

    fn subscribe_to_agent_panel(
        &mut self,
        workspace: &Entity<Workspace>,
        agent_panel: &Entity<AgentPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = workspace.downgrade();
        cx.subscribe_in(
            agent_panel,
            window,
            move |this, agent_panel, event: &AgentPanelEvent, window, cx| match event {
                AgentPanelEvent::ActiveViewChanged
                | AgentPanelEvent::ActiveViewFocused
                | AgentPanelEvent::EntryChanged => {
                    this.sync_active_entry_from_panel(agent_panel, cx);
                    this.schedule_update_entries(false, cx);
                }
                AgentPanelEvent::TerminalCloseRequested { metadata } => {
                    if let Some(workspace) = workspace.upgrade() {
                        let workspace = ThreadEntryWorkspace::Open(workspace);
                        this.close_terminal(metadata, &workspace, window, cx);
                    }
                }
                AgentPanelEvent::ThreadInteracted { thread_id } => {
                    this.record_thread_interacted(thread_id, cx);
                    this.schedule_update_entries(false, cx);
                }
            },
        )
        .detach();
    }

    fn sync_active_entry_from_active_workspace(&mut self, cx: &App) {
        let panel = self
            .active_workspace(cx)
            .and_then(|ws| ws.read(cx).panel::<AgentPanel>(cx));
        if let Some(panel) = panel {
            self.sync_active_entry_from_panel(&panel, cx);
        }
    }

    /// When switching workspaces, the active panel may still be showing
    /// a thread that was archived from a different workspace. In that
    /// case, create a fresh draft so the panel has valid content and
    /// `active_entry` can point at it.
    fn replace_archived_panel_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
            return;
        };
        let Some(thread_id) = panel.read(cx).active_thread_id(cx) else {
            return;
        };
        let is_archived = ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .is_some_and(|m| m.archived);
        if is_archived {
            self.create_new_thread(&workspace, window, cx);
        }
    }

    /// Syncs `active_entry` from the agent panel's current state.
    /// Called from `ActiveViewChanged` — the panel has settled into its
    /// new view, so we can safely read it without race conditions.
    ///
    /// Also resolves `pending_thread_activation` when the panel's
    /// active thread matches the pending activation.
    fn sync_active_entry_from_panel(&mut self, agent_panel: &Entity<AgentPanel>, cx: &App) -> bool {
        let Some(active_workspace) = self.active_workspace(cx) else {
            return false;
        };

        // Only sync when the event comes from the active workspace's panel.
        let is_active_panel = active_workspace
            .read(cx)
            .panel::<AgentPanel>(cx)
            .is_some_and(|p| p == *agent_panel);
        if !is_active_panel {
            return false;
        }

        let panel = agent_panel.read(cx);

        if let Some(pending_thread_id) = self.pending_thread_activation {
            let panel_thread_id = panel
                .active_conversation_view()
                .map(|cv| cv.read(cx).parent_id());

            if panel_thread_id == Some(pending_thread_id) {
                let session_id = panel
                    .active_agent_thread(cx)
                    .map(|thread| thread.read(cx).session_id().clone());
                self.active_entry = Some(ActiveEntry::Thread {
                    thread_id: pending_thread_id,
                    session_id,
                    workspace: active_workspace,
                });
                self.pending_thread_activation = None;
                return true;
            }
            // Pending activation not yet resolved — keep current active_entry.
            return false;
        }

        if let Some(terminal_id) = panel.active_terminal_id() {
            self.active_entry = Some(ActiveEntry::Terminal {
                terminal_id,
                workspace: active_workspace,
            });
        } else if let Some(thread_id) = panel.active_thread_id(cx) {
            let is_archived = ThreadMetadataStore::global(cx)
                .read(cx)
                .entry(thread_id)
                .is_some_and(|m| m.archived);
            if !is_archived {
                let session_id = panel
                    .active_agent_thread(cx)
                    .map(|thread| thread.read(cx).session_id().clone());
                self.active_entry = Some(ActiveEntry::Thread {
                    thread_id,
                    session_id,
                    workspace: active_workspace,
                });
            }
        }

        false
    }

    fn observe_docks(&mut self, workspace: &Entity<Workspace>, cx: &mut Context<Self>) {
        let docks: Vec<_> = workspace
            .read(cx)
            .all_docks()
            .into_iter()
            .cloned()
            .collect();
        let workspace = workspace.downgrade();
        for dock in docks {
            let workspace = workspace.clone();
            cx.observe(&dock, move |this, dock, cx| {
                if dock.read(cx).panel::<Sidebar>().is_some() {
                    return;
                }

                let Some(workspace) = workspace.upgrade() else {
                    return;
                };
                if !this.is_active_workspace(&workspace, cx) {
                    return;
                }

                cx.notify();
            })
            .detach();
        }
    }

    /// Opens a new workspace for a group that has no open workspaces.
    fn open_workspace_for_group(
        &mut self,
        project_group_key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let path_list = project_group_key.path_list().clone();
        let host = project_group_key.host().cloned();
        let provisional_key = Some(project_group_key.clone());
        let active_workspace = multi_workspace.read(cx).workspace().clone();
        let modal_workspace = active_workspace.clone();

        let task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                path_list,
                host,
                provisional_key,
                |options, window, cx| connect_remote(active_workspace, options, window, cx),
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        });

        cx.spawn_in(window, async move |_this, cx| {
            let result = task.await;
            remote_connection::dismiss_connection_modal(&modal_workspace, cx);
            result?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn open_workspace_and_create_entry(
        &mut self,
        project_group_key: &ProjectGroupKey,
        target: NewEntryTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let path_list = project_group_key.path_list().clone();
        let host = project_group_key.host().cloned();
        let provisional_key = Some(project_group_key.clone());
        let active_workspace = multi_workspace.read(cx).workspace().clone();

        let task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                path_list,
                host,
                provisional_key,
                |options, window, cx| connect_remote(active_workspace, options, window, cx),
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        });

        cx.spawn_in(window, async move |this, cx| {
            let workspace = task.await?;
            this.update_in(cx, |this, window, cx| match target {
                NewEntryTarget::LastCreatedKind => this.create_new_entry(&workspace, window, cx),
                NewEntryTarget::Terminal => this.create_new_terminal(&workspace, window, cx),
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    /// Rebuilds the sidebar contents from current workspace and thread state.
    ///
    /// Iterates [`MultiWorkspace::project_group_keys`] to determine project
    /// groups, then populates thread entries from the metadata store and
    /// merges live thread info from active agent panels.
    ///
    /// Aim for a single forward pass over workspaces and threads plus an
    /// O(T log T) sort. Avoid adding extra scans over the data.
    ///
    /// Properties:
    ///
    /// - Should always show every workspace in the multiworkspace
    ///     - If you have no threads, and two workspaces for the worktree and the main workspace, make sure at least one is shown
    /// - Should always show every thread, associated with each workspace in the multiworkspace
    /// - After every build_contents, our "active" state should exactly match the current workspace's, current agent panel's current thread.
    fn rebuild_contents(&mut self, cx: &App) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let mw = multi_workspace.read(cx);
        let workspaces: Vec<_> = mw.workspaces().cloned().collect();
        let active_workspace = Some(mw.workspace().clone());

        let agent_server_store = workspaces
            .first()
            .map(|ws| ws.read(cx).project().read(cx).agent_server_store().clone());

        let query = self.filter_editor.read(cx).text(cx);

        let previous = mem::take(&mut self.contents);

        let old_statuses = &self.live_thread_statuses;

        let mut entries = Vec::new();
        let mut notified_threads = previous.notified_threads;
        let mut notified_terminals: HashSet<TerminalId> = HashSet::new();
        let mut new_live_statuses: HashMap<acp::SessionId, (AgentThreadStatus, ThreadId)> =
            HashMap::new();
        let mut current_session_ids: HashSet<acp::SessionId> = HashSet::new();
        let mut current_thread_ids: HashSet<agent_ui::ThreadId> = HashSet::new();
        let mut current_terminal_ids: HashSet<TerminalId> = HashSet::new();
        let mut project_header_indices: Vec<usize> = Vec::new();
        let mut seen_thread_ids: HashSet<agent_ui::ThreadId> = HashSet::new();
        let mut seen_terminal_ids: HashSet<TerminalId> = HashSet::new();

        let has_open_projects = workspaces
            .iter()
            .any(|ws| !workspace_path_list(ws, cx).paths().is_empty());

        let resolve_agent_icon = |agent_id: &AgentId| -> (IconName, Option<SharedString>) {
            let agent = Agent::from(agent_id.clone());
            let icon = match agent {
                Agent::NativeAgent => IconName::ZedAgent,
                Agent::Custom { .. } => IconName::SquareDot,

                _ => IconName::ZedAgent,
            };
            let icon_from_external_svg = agent_server_store
                .as_ref()
                .and_then(|store| store.read(cx).agent_icon(&agent_id));
            (icon, icon_from_external_svg)
        };

        let groups = mw.project_groups(cx);
        let mut live_notified_terminal_ids: HashSet<TerminalId> = HashSet::new();
        for workspace in &workspaces {
            if let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                live_notified_terminal_ids.extend(
                    agent_panel
                        .read(cx)
                        .terminals(cx)
                        .into_iter()
                        .filter_map(|terminal| terminal.has_notification.then_some(terminal.id)),
                );
            }
        }

        let mut all_paths: Vec<PathBuf> = groups
            .iter()
            .flat_map(|group| group.key.path_list().paths().iter().cloned())
            .collect();
        all_paths.sort_unstable();
        all_paths.dedup();
        let path_details =
            util::disambiguate::compute_disambiguation_details(&all_paths, |path, detail| {
                project::path_suffix(path, detail)
            });
        let path_detail_map: HashMap<PathBuf, usize> =
            all_paths.into_iter().zip(path_details).collect();

        let mut branch_by_path: HashMap<PathBuf, SharedString> = HashMap::new();
        for ws in &workspaces {
            let project = ws.read(cx).project().read(cx);
            for repo in project.repositories(cx).values() {
                let snapshot = repo.read(cx).snapshot();
                if let Some(branch) = &snapshot.branch {
                    branch_by_path.insert(
                        snapshot.work_directory_abs_path.to_path_buf(),
                        SharedString::from(Arc::<str>::from(branch.name())),
                    );
                }
                for linked_wt in snapshot.linked_worktrees() {
                    if let Some(branch) = linked_wt.branch_name() {
                        branch_by_path.insert(
                            linked_wt.path.clone(),
                            SharedString::from(Arc::<str>::from(branch)),
                        );
                    }
                }
            }
        }

        for group in &groups {
            let group_key = &group.key;
            let group_workspaces = &group.workspaces;

            let workspace_by_path_list: HashMap<PathList, &Entity<Workspace>> = group_workspaces
                .iter()
                .map(|ws| (workspace_path_list(ws, cx), ws))
                .collect();
            let resolve_workspace = |folder_paths: &PathList| -> ThreadEntryWorkspace {
                workspace_by_path_list
                    .get(folder_paths)
                    .map(|ws| ThreadEntryWorkspace::Open((*ws).clone()))
                    .unwrap_or_else(|| ThreadEntryWorkspace::Closed {
                        folder_paths: folder_paths.clone(),
                        project_group_key: group_key.clone(),
                    })
            };
            let linked_worktree_path_lists =
                linked_worktree_path_lists_for_workspaces(group_workspaces, cx);
            let make_terminal_entry =
                |metadata: TerminalThreadMetadata, workspace: ThreadEntryWorkspace| {
                    let worktrees =
                        worktree_info_from_thread_paths(&metadata.worktree_paths, &branch_by_path);
                    let has_notification =
                        live_notified_terminal_ids.contains(&metadata.terminal_id);
                    TerminalEntry {
                        metadata,
                        workspace,
                        worktrees,
                        has_notification,
                        highlight_positions: Vec::new(),
                    }
                };

            let mut terminals = Vec::new();
            let terminal_store = TerminalThreadMetadataStore::global(cx);
            let group_host = group_key.host();
            let mut push_terminal_metadata =
                |metadata: TerminalThreadMetadata, workspace: ThreadEntryWorkspace| {
                    if !seen_terminal_ids.insert(metadata.terminal_id) {
                        return;
                    }
                    terminals.push(make_terminal_entry(metadata, workspace));
                };
            for row in terminal_store
                .read(cx)
                .entries_for_main_worktree_path(group_key.path_list(), group_host)
                .cloned()
            {
                let workspace = resolve_workspace(row.folder_paths());
                push_terminal_metadata(row, workspace);
            }
            for row in terminal_store
                .read(cx)
                .entries_for_path(group_key.path_list(), group_host)
                .cloned()
            {
                let workspace = resolve_workspace(row.folder_paths());
                push_terminal_metadata(row, workspace);
            }
            for ws in group_workspaces {
                let ws_paths = workspace_path_list(ws, cx);
                if ws_paths.paths().is_empty() {
                    continue;
                }
                for row in terminal_store
                    .read(cx)
                    .entries_for_path(&ws_paths, group_host)
                    .cloned()
                {
                    push_terminal_metadata(row, ThreadEntryWorkspace::Open(ws.clone()));
                }
            }
            for worktree_path_list in &linked_worktree_path_lists {
                for row in terminal_store
                    .read(cx)
                    .entries_for_path(worktree_path_list, group_host)
                    .cloned()
                {
                    push_terminal_metadata(
                        row,
                        ThreadEntryWorkspace::Closed {
                            folder_paths: worktree_path_list.clone(),
                            project_group_key: group_key.clone(),
                        },
                    );
                }
            }
            current_terminal_ids.extend(
                terminals
                    .iter()
                    .map(|terminal| terminal.metadata.terminal_id),
            );
            notified_terminals.extend(terminals.iter().filter_map(|terminal| {
                terminal
                    .has_notification
                    .then_some(terminal.metadata.terminal_id)
            }));
            if group_key.path_list().paths().is_empty() {
                continue;
            }

            let label = group_key.display_name(&path_detail_map);

            let is_collapsed = self.is_group_collapsed(group_key, cx);
            let should_load_threads =
                !is_collapsed || !query.is_empty() || self.agent_filter.is_some();

            let is_active = active_workspace
                .as_ref()
                .is_some_and(|active| group_workspaces.contains(active));

            // Collect live thread infos from all workspaces in this group.
            let live_infos = group_workspaces
                .iter()
                .flat_map(|ws| all_thread_infos_for_workspace(ws, cx));

            let mut threads: Vec<Arc<ThreadEntry>> = Vec::new();
            let mut has_running_threads = false;
            let mut waiting_thread_count: usize = 0;
            let group_host = group_key.host();

            if should_load_threads {
                let thread_store = ThreadMetadataStore::global(cx);

                let make_thread_entry =
                    |row: ThreadMetadata, workspace: ThreadEntryWorkspace| -> Arc<ThreadEntry> {
                        let (icon, icon_from_external_svg) = resolve_agent_icon(&row.agent_id);
                        let worktrees =
                            worktree_info_from_thread_paths(&row.worktree_paths, &branch_by_path);
                        // Start drafts as `WithContent`; the post-processing
                        // pass below downgrades them to `Empty` if no draft
                        // label can be derived.
                        let draft = row.is_draft().then_some(DraftKind::WithContent);
                        Arc::new(ThreadEntry {
                            metadata: row,
                            icon,
                            icon_from_external_svg,
                            status: AgentThreadStatus::default(),
                            workspace,
                            is_live: false,
                            is_background: false,
                            is_title_generating: false,
                            draft,
                            highlight_positions: Vec::new(),
                            worktrees,
                            diff_stats: DiffStats::default(),
                        })
                    };

                // Main code path: one query per group via main_worktree_paths.
                // The main_worktree_paths column is set on all new threads and
                // points to the group's canonical paths regardless of which
                // linked worktree the thread was opened in.
                for row in thread_store
                    .read(cx)
                    .entries_for_main_worktree_path(group_key.path_list(), group_host)
                    .cloned()
                {
                    if !seen_thread_ids.insert(row.thread_id) {
                        continue;
                    }
                    let workspace = resolve_workspace(row.folder_paths());
                    threads.push(make_thread_entry(row, workspace));
                }

                // Legacy threads did not have `main_worktree_paths` populated, so they
                // must be queried by their `folder_paths`.

                // Load any legacy threads for the main worktrees of this project group.
                for row in thread_store
                    .read(cx)
                    .entries_for_path(group_key.path_list(), group_host)
                    .cloned()
                {
                    if !seen_thread_ids.insert(row.thread_id) {
                        continue;
                    }
                    let workspace = resolve_workspace(row.folder_paths());
                    threads.push(make_thread_entry(row, workspace));
                }

                // Also surface any thread whose `folder_paths` equals
                // one of this group's open workspaces' root paths.
                // The three lookups above can all miss when the
                // thread's stored `main_worktree_paths` disagree with
                // the group key (for example, a stale row whose main
                // paths equal its folder paths for a linked-worktree
                // workspace). The thread will be rewritten into the
                // correct shape the next time `handle_conversation_event`
                // fires, but until then the sidebar should still show
                // it under the group whose workspace it actually
                // belongs to.
                for ws in group_workspaces {
                    let ws_paths = workspace_path_list(ws, cx);
                    if ws_paths.paths().is_empty() {
                        continue;
                    }
                    for row in thread_store
                        .read(cx)
                        .entries_for_path(&ws_paths, group_host)
                        .cloned()
                    {
                        if !seen_thread_ids.insert(row.thread_id) {
                            continue;
                        }
                        threads.push(make_thread_entry(
                            row,
                            ThreadEntryWorkspace::Open(ws.clone()),
                        ));
                    }
                }

                // Load any legacy threads for any single linked worktree of this project group.
                for worktree_path_list in &linked_worktree_path_lists {
                    for row in thread_store
                        .read(cx)
                        .entries_for_path(worktree_path_list, group_host)
                        .cloned()
                    {
                        if !seen_thread_ids.insert(row.thread_id) {
                            continue;
                        }
                        threads.push(make_thread_entry(
                            row,
                            ThreadEntryWorkspace::Closed {
                                folder_paths: worktree_path_list.clone(),
                                project_group_key: group_key.clone(),
                            },
                        ));
                    }
                }

                for thread in &mut threads {
                    if thread.draft.is_none() {
                        continue;
                    }
                    if let Some((label, kind)) = draft_display_label_for_thread_metadata(
                        &thread.metadata,
                        &thread.workspace,
                        cx,
                    ) {
                        let thread = Arc::make_mut(thread);
                        thread.metadata.title = Some(label);
                        thread.draft = Some(kind);
                    }
                }
                threads.retain(|thread| thread.draft.is_none() || thread.metadata.title.is_some());

                // Keep empty drafts only while their thread is active; preserve
                // drafts with content because they hold user-typed state.
                let pending_activation = self.pending_thread_activation;
                let active_panel_thread_id = active_workspace
                    .as_ref()
                    .and_then(|ws| ws.read(cx).panel::<AgentPanel>(cx))
                    .and_then(|panel| panel.read(cx).active_thread_id(cx));
                threads.retain(|thread| {
                    if thread.draft != Some(DraftKind::Empty) {
                        return true;
                    }
                    if pending_activation.is_some() {
                        return false;
                    }
                    Some(thread.metadata.thread_id) == active_panel_thread_id
                });

                // Build a lookup from live_infos and compute running/waiting
                // counts in a single pass.
                let mut live_info_by_session: HashMap<acp::SessionId, ActiveThreadInfo> =
                    HashMap::new();
                for info in live_infos {
                    if info.status == AgentThreadStatus::Running {
                        has_running_threads = true;
                    }
                    if info.status == AgentThreadStatus::WaitingForConfirmation {
                        waiting_thread_count += 1;
                    }
                    live_info_by_session.insert(info.session_id.clone(), info);
                }

                // Merge live info into threads and update notification state
                // in a single pass.
                for thread in &mut threads {
                    if let Some(session_id) = thread.metadata.session_id.clone() {
                        if let Some(info) = live_info_by_session.get(&session_id) {
                            let status = info.status;
                            let thread_id = thread.metadata.thread_id;
                            Arc::make_mut(thread).apply_active_info(info);
                            new_live_statuses.insert(session_id, (status, thread_id));
                        }
                    }

                    let session_id = &thread.metadata.session_id;
                    let is_active_thread = self.active_entry.as_ref().is_some_and(|entry| {
                        entry.is_active_thread(&thread.metadata.thread_id)
                            && active_workspace
                                .as_ref()
                                .is_some_and(|active| active == entry.workspace())
                    });

                    if thread.status == AgentThreadStatus::Completed
                        && !is_active_thread
                        && session_id
                            .as_ref()
                            .and_then(|sid| old_statuses.get(sid))
                            .is_some_and(|(s, _)| *s == AgentThreadStatus::Running)
                    {
                        notified_threads.insert(thread.metadata.thread_id);
                    }

                    if is_active_thread && !thread.is_background {
                        notified_threads.remove(&thread.metadata.thread_id);
                    }
                }

                threads.sort_by(|a, b| {
                    let a_time = Self::thread_display_time(&a.metadata);
                    let b_time = Self::thread_display_time(&b.metadata);
                    b_time.cmp(&a_time)
                });
            } else {
                for info in live_infos {
                    if info.status == AgentThreadStatus::Running {
                        has_running_threads = true;
                    }
                    if info.status == AgentThreadStatus::WaitingForConfirmation {
                        waiting_thread_count += 1;
                    }
                    // Resolve the thread_id for this session so we can
                    // track its status and detect transitions even while
                    // the group is collapsed.
                    let thread_id = old_statuses
                        .get(&info.session_id)
                        .map(|(_, tid)| *tid)
                        .or_else(|| {
                            ThreadMetadataStore::global(cx)
                                .read(cx)
                                .entry_by_session(&info.session_id)
                                .map(|m| m.thread_id)
                        });

                    if let Some(thread_id) = thread_id {
                        let old_status = old_statuses.get(&info.session_id).map(|(s, _)| *s);
                        new_live_statuses.insert(info.session_id.clone(), (info.status, thread_id));
                        if info.status == AgentThreadStatus::Completed
                            && old_status == Some(AgentThreadStatus::Running)
                        {
                            notified_threads.insert(thread_id);
                        }
                    }
                }

                if is_active
                    && let Some(ActiveEntry::Thread { thread_id, .. }) = self.active_entry.as_ref()
                {
                    notified_threads.remove(thread_id);
                }
            }

            if let Some(filter) = &self.agent_filter {
                threads.retain(|thread| thread.draft.is_none() && filter.matches(&thread.metadata));
                terminals.clear();
                if threads.is_empty() {
                    continue;
                }
            }

            let has_visible_rows = !threads.is_empty() || !terminals.is_empty();
            let has_stored_thread_rows = !should_load_threads && !has_visible_rows && {
                let store = ThreadMetadataStore::global(cx).read(cx);
                store
                    .entries_for_main_worktree_path(group_key.path_list(), group_host)
                    .any(|metadata| {
                        let workspace = resolve_workspace(metadata.folder_paths());
                        thread_metadata_would_render_sidebar_row(metadata, &workspace, cx)
                    })
                    || store
                        .entries_for_path(group_key.path_list(), group_host)
                        .any(|metadata| {
                            let workspace = resolve_workspace(metadata.folder_paths());
                            thread_metadata_would_render_sidebar_row(metadata, &workspace, cx)
                        })
            };
            let has_threads = has_visible_rows || has_stored_thread_rows;

            if !query.is_empty() {
                let workspace_highlight_positions =
                    fuzzy_match_positions(&query, &label).unwrap_or_default();
                let workspace_matched = !workspace_highlight_positions.is_empty();

                let mut matched_threads: Vec<Arc<ThreadEntry>> = Vec::new();
                let notes_store = notes::NotesStore::try_global(cx);
                let lowercase_query = query.to_lowercase();
                for mut thread in threads {
                    let mut worktree_matched = false;
                    // The user's context note counts as part of the thread when searching.
                    let context_matched = notes_store.as_ref().is_some_and(|store| {
                        store
                            .read(cx)
                            .note_for_thread(&thread.metadata.thread_id.to_key_string())
                            .is_some_and(|note| note.body.to_lowercase().contains(&lowercase_query))
                    });
                    {
                        let thread = Arc::make_mut(&mut thread);
                        let title = thread.metadata.display_title();
                        if let Some(positions) = fuzzy_match_positions(&query, title.as_ref()) {
                            thread.highlight_positions = positions;
                        }
                        for worktree in &mut thread.worktrees {
                            let Some(name) = worktree.worktree_name.as_ref() else {
                                continue;
                            };
                            if let Some(positions) = fuzzy_match_positions(&query, name) {
                                worktree.highlight_positions = positions;
                                worktree_matched = true;
                            }
                        }
                    }
                    if workspace_matched
                        || !thread.highlight_positions.is_empty()
                        || worktree_matched
                        || context_matched
                    {
                        matched_threads.push(thread);
                    }
                }

                let mut matched_terminals: Vec<TerminalEntry> = Vec::new();
                for mut terminal in terminals {
                    let mut terminal_matched = false;
                    let terminal_title = terminal.metadata.display_title();
                    if let Some(positions) = fuzzy_match_positions(&query, terminal_title.as_ref())
                    {
                        terminal.highlight_positions = positions;
                        terminal_matched = true;
                    }
                    let mut worktree_matched = false;
                    for worktree in &mut terminal.worktrees {
                        let Some(name) = worktree.worktree_name.as_ref() else {
                            continue;
                        };
                        if let Some(positions) = fuzzy_match_positions(&query, name) {
                            worktree.highlight_positions = positions;
                            worktree_matched = true;
                        }
                    }
                    if workspace_matched || terminal_matched || worktree_matched {
                        matched_terminals.push(terminal);
                    }
                }

                if matched_threads.is_empty() && matched_terminals.is_empty() && !workspace_matched
                {
                    continue;
                }

                // Check for notifications: threads that completed while not active.
                let has_thread_notifications = matched_threads
                    .iter()
                    .any(|t| notified_threads.contains(&t.metadata.thread_id));
                let has_terminal_notifications = matched_terminals
                    .iter()
                    .any(|t| notified_terminals.contains(&t.metadata.terminal_id));

                project_header_indices.push(entries.len());
                entries.push(ListEntry::ProjectHeader {
                    key: group_key.clone(),
                    label,
                    highlight_positions: workspace_highlight_positions,
                    has_running_threads,
                    waiting_thread_count,
                    has_notifications: has_thread_notifications || has_terminal_notifications,
                    is_active,
                    has_threads,
                });

                Self::push_entries_by_display_time(
                    &mut entries,
                    matched_terminals,
                    matched_threads,
                    &mut current_session_ids,
                    &mut current_thread_ids,
                );
            } else {
                let has_terminal_notifications = terminals
                    .iter()
                    .any(|t| notified_terminals.contains(&t.metadata.terminal_id));

                // When collapsed, threads aren't loaded into `threads`, so we
                // query the store for thread IDs to check notifications and
                // to prevent the retain below from purging them.
                let has_thread_notifications = if threads.is_empty() && !notified_threads.is_empty()
                {
                    let thread_store = ThreadMetadataStore::global(cx);
                    let store = thread_store.read(cx);
                    let group_thread_ids = store
                        .entries_for_main_worktree_path(group_key.path_list(), group_host)
                        .chain(store.entries_for_path(group_key.path_list(), group_host))
                        .map(|m| m.thread_id)
                        .collect::<HashSet<_>>();
                    current_thread_ids.extend(group_thread_ids.iter());
                    group_thread_ids
                        .iter()
                        .any(|id| notified_threads.contains(id))
                } else {
                    threads
                        .iter()
                        .any(|t| notified_threads.contains(&t.metadata.thread_id))
                };

                project_header_indices.push(entries.len());
                entries.push(ListEntry::ProjectHeader {
                    key: group_key.clone(),
                    label,
                    highlight_positions: Vec::new(),
                    has_running_threads,
                    waiting_thread_count,
                    has_notifications: has_thread_notifications || has_terminal_notifications,
                    is_active,
                    has_threads,
                });

                if is_collapsed {
                    continue;
                }

                Self::push_entries_by_display_time(
                    &mut entries,
                    terminals,
                    threads,
                    &mut current_session_ids,
                    &mut current_thread_ids,
                );
            }
        }

        notified_threads.retain(|id| current_thread_ids.contains(id));

        self.thread_last_accessed
            .retain(|id, _| current_thread_ids.contains(id));
        self.terminal_last_accessed
            .retain(|id, _| current_terminal_ids.contains(id));

        self.live_thread_statuses = new_live_statuses;

        self.contents = SidebarContents {
            entries,
            notified_threads,
            notified_terminals,
            project_header_indices,
            has_open_projects,
        };
    }

    fn schedule_update_entries(&mut self, select_first_after_update: bool, cx: &mut Context<Self>) {
        if self.update_task.is_some() && !select_first_after_update {
            return;
        }

        self.update_task = Some(cx.spawn(async move |this, cx| {
            this.update(cx, |this, cx| {
                this.update_task = None;
                this.update_entries(cx);
                if select_first_after_update {
                    this.select_first_entry();
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Rebuilds the sidebar's visible entries from already-cached state.
    fn update_entries(&mut self, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        if !multi_workspace.read(cx).multi_workspace_enabled(cx) {
            return;
        }

        self.move_saved_entries_of_open_checkouts(&multi_workspace, cx);
        regroup_unused_legacy_delta_project_groups(&multi_workspace, cx);

        let had_notifications = self.has_notifications(cx);
        let previous_shapes: Vec<EntryShape> =
            self.entry_shapes(multi_workspace.read(cx)).collect();

        self.rebuild_contents(cx);
        self.watch_thread_context_notes(cx);
        self.refresh_task_agents(cx);
        self.refresh_refilled_draft_times(cx);
        self.refresh_draft_editor_observations(cx);

        // Preserve measurements for unchanged entries so sticky headers do not flicker.
        self.apply_list_state_diff(&previous_shapes, multi_workspace.read(cx));

        self.prefetch_worktree_default_branches(cx);

        if had_notifications != self.has_notifications(cx) {
            multi_workspace.update(cx, |_, cx| {
                cx.notify();
            });
        }

        cx.notify();
    }

    /// Splices only the changed entry range, leaving unchanged item measurements intact.
    fn apply_list_state_diff(
        &self,
        previous_shapes: &[EntryShape],
        multi_workspace: &MultiWorkspace,
    ) {
        let mut new_iter = self.entry_shapes(multi_workspace);
        let mut prefix_len = 0;
        let leading_new = loop {
            match (previous_shapes.get(prefix_len), new_iter.next()) {
                (Some(prev), Some(next)) if *prev == next => prefix_len += 1,
                (None, None) => return,
                (_, leading) => break leading,
            }
        };

        let new_tail: Vec<EntryShape> = leading_new.into_iter().chain(new_iter).collect();
        let prev_tail = &previous_shapes[prefix_len..];
        let suffix_len = prev_tail
            .iter()
            .rev()
            .zip(new_tail.iter().rev())
            .take_while(|(prev, next)| prev == next)
            .count();

        let old_changed = prefix_len..previous_shapes.len() - suffix_len;
        let new_changed_count = new_tail.len() - suffix_len;
        self.list_state.splice(old_changed, new_changed_count);
    }

    fn entry_shapes<'a>(
        &'a self,
        multi_workspace: &'a MultiWorkspace,
    ) -> impl Iterator<Item = EntryShape> + 'a {
        self.contents.entries.iter().map(move |entry| match entry {
            ListEntry::ProjectHeader {
                key, has_threads, ..
            } => EntryShape::ProjectHeader {
                key: key.clone(),
                has_threads: *has_threads,
                is_collapsed: multi_workspace
                    .group_state_by_key(key)
                    .map(|state| !state.expanded)
                    .unwrap_or(false),
            },
            ListEntry::Thread(thread) => EntryShape::Thread(thread.metadata.thread_id),
            ListEntry::Terminal(terminal) => EntryShape::Terminal(terminal.metadata.terminal_id),
        })
    }

    /// Detects drafts that just went from empty back to having content and
    /// refreshes their interaction time to now, so a re-filled draft sorts to
    /// the top of the list instead of falling back to its original creation time.
    fn refresh_refilled_draft_times(&mut self, cx: &mut Context<Self>) {
        let mut new_kinds: HashMap<ThreadId, DraftKind> = HashMap::new();
        let mut refilled: Vec<ThreadId> = Vec::new();

        for entry in &self.contents.entries {
            let ListEntry::Thread(thread) = entry else {
                continue;
            };
            let Some(kind) = thread.draft else {
                continue;
            };
            let thread_id = thread.metadata.thread_id;

            if kind == DraftKind::WithContent
                && self.draft_kinds.get(&thread_id) == Some(&DraftKind::Empty)
            {
                refilled.push(thread_id);
            }
            new_kinds.insert(thread_id, kind);
        }
        self.draft_kinds = new_kinds;

        if refilled.is_empty() {
            return;
        }

        let now = Utc::now();

        ThreadMetadataStore::global(cx).update(cx, |store, store_cx| {
            for thread_id in refilled {
                store.update_interacted_at(&thread_id, now, store_cx);
            }
        });
    }

    /// Re-establishes subscriptions to each visible draft's message editor
    /// so we rebuild entries (and their displayed titles) as the user types.
    fn refresh_draft_editor_observations(&mut self, cx: &mut Context<Self>) {
        self._draft_editor_observations.clear();
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let draft_conversation_views: Vec<Entity<agent_ui::ConversationView>> = multi_workspace
            .read(cx)
            .workspaces()
            .filter_map(|ws| ws.read(cx).panel::<AgentPanel>(cx))
            .flat_map(|panel| panel.read(cx).conversation_views())
            .collect();

        for cv in draft_conversation_views {
            if let Some(thread_view) = cv.read(cx).active_thread() {
                let editor = thread_view.read(cx).message_editor.clone();
                self._draft_editor_observations.push(cx.subscribe(
                    &editor,
                    |this, _editor, event, cx| match event {
                        MessageEditorEvent::Edited => this.schedule_update_entries(false, cx),
                        _ => (),
                    },
                ));
            }
            // Also subscribe to the ConversationView itself so that editor
            // replacements during lifecycle transitions (Loading →
            // Connected) re-wire the editor observation above.
            self._draft_editor_observations.push(cx.subscribe(
                &cv,
                |this, _cv, _event: &StateChange, cx| {
                    this.schedule_update_entries(false, cx);
                },
            ));
        }
    }

    fn select_first_entry(&mut self) {
        self.selection = self
            .contents
            .entries
            .iter()
            .position(|entry| matches!(entry, ListEntry::Thread(_) | ListEntry::Terminal(_)))
            .or_else(|| {
                if self.contents.entries.is_empty() {
                    None
                } else {
                    Some(0)
                }
            });
    }

    fn render_list_entry(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(entry) = self.contents.entries.get(ix) else {
            return div().into_any_element();
        };
        let is_focused = self.focus_handle.is_focused(window);
        // is_selected means the keyboard selector is here.
        let is_selected = is_focused && self.selection == Some(ix);

        let is_group_header_after_first =
            ix > 0 && matches!(entry, ListEntry::ProjectHeader { .. });

        let is_active = self
            .active_entry
            .as_ref()
            .is_some_and(|active| active.matches_entry(entry));

        let rendered = match entry {
            ListEntry::ProjectHeader {
                key,
                label,
                highlight_positions,
                has_running_threads,
                waiting_thread_count,
                has_notifications,
                is_active: is_active_group,
                has_threads,
            } => {
                self.project_header_menu_handles.entry(ix).or_default();
                self.project_header_new_thread_menu_handles
                    .entry(ix)
                    .or_default();

                self.render_project_header(
                    ix,
                    false,
                    key,
                    label,
                    highlight_positions,
                    *has_running_threads,
                    *waiting_thread_count,
                    *has_notifications,
                    *is_active_group,
                    is_selected,
                    *has_threads,
                    // has_active_draft,
                    cx,
                )
            }
            ListEntry::Thread(thread) => self.render_thread(ix, thread, is_active, is_selected, cx),
            ListEntry::Terminal(terminal) => {
                self.render_terminal(ix, terminal, is_active, is_selected, cx)
            }
        };

        if is_group_header_after_first {
            v_flex()
                .w_full()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .child(rendered)
                .into_any_element()
        } else {
            rendered
        }
    }

    fn render_remote_project_icon(
        &self,
        ix: usize,
        host: Option<&RemoteConnectionOptions>,
    ) -> Option<AnyElement> {
        let remote_icon_per_type = match host? {
            RemoteConnectionOptions::Wsl(_) => IconName::Linux,
            RemoteConnectionOptions::Docker(_) => IconName::Box,
            _ => IconName::Server,
        };

        Some(
            div()
                .id(format!("remote-project-icon-{}", ix))
                .child(
                    Icon::new(remote_icon_per_type)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .tooltip(Tooltip::text("Remote Project"))
                .into_any_element(),
        )
    }

    fn render_project_header(
        &self,
        ix: usize,
        is_sticky: bool,
        key: &ProjectGroupKey,
        label: &SharedString,
        highlight_positions: &[usize],
        has_running_threads: bool,
        waiting_thread_count: usize,
        has_notifications: bool,
        is_active: bool,
        is_focused: bool,
        has_threads: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let host = key.host();

        let has_filter = self.has_filter_query(cx);

        let id_prefix = if is_sticky { "sticky-" } else { "" };
        let id = SharedString::from(format!("{id_prefix}project-header-{ix}"));
        let group_name = SharedString::from(format!("{id_prefix}header-group-{ix}"));

        let is_collapsed = self.is_group_collapsed(key, cx);
        let disclosure_icon = if is_collapsed {
            IconName::ChevronRight
        } else {
            IconName::ChevronDown
        };

        let key_for_toggle = key.clone();
        let key_for_focus = key.clone();

        let color = cx.theme().colors();
        let base_bg = sidebar_row_background(cx);

        // The fade gradient renders as a visible patch on transparent windows,
        // so truncate the label instead.
        let opaque_window = cx.theme().window_background_appearance()
            == WindowBackgroundAppearance::Opaque
            && base_bg.a >= 1.0;

        let label = if highlight_positions.is_empty() {
            Label::new(label.clone())
                .when(!is_active, |this| this.color(Color::Muted))
                .when(!opaque_window, |this| this.truncate())
                .into_any_element()
        } else {
            HighlightedLabel::new(label.clone(), highlight_positions.to_vec())
                .when(!is_active, |this| this.color(Color::Muted))
                .when(!opaque_window, |this| this.truncate())
                .into_any_element()
        };

        let hover_solid = sidebar_row_hover_background(cx);
        let active_solid = hover_solid;

        let group_name_for_gradient = group_name.clone();
        let gradient_overlay = move || {
            GradientFade::new(base_bg, hover_solid, active_solid)
                .width(px(92.0))
                .right(px(-2.0))
                .gradient_stop(0.7)
                .when(!has_filter, |this| {
                    this.group_name(group_name_for_gradient.clone())
                })
        };

        let header = h_flex()
            .id(id)
            .group(&group_name)
            .when(!has_filter, |this| this.cursor_pointer())
            .relative()
            .h(Tab::content_height(cx))
            .w_full()
            .pl_2()
            .pr_1p5()
            .justify_between()
            .border_1()
            .border_r_2()
            .map(|this| {
                if is_focused {
                    this.border_color(color.panel_focused_border)
                } else {
                    this.border_color(gpui::transparent_black())
                }
            })
            .when(!has_filter, |this| {
                this.hover(|s| s.bg(color.ghost_element_hover))
                    .group_active(&group_name, |s| s.bg(color.ghost_element_active))
            })
            .child(
                h_flex()
                    .relative()
                    .min_w_0()
                    .w_full()
                    .gap_1()
                    .child(label)
                    .when_some(self.render_remote_project_icon(ix, host), |this, icon| {
                        this.child(icon)
                    })
                    .when(is_collapsed, |this| {
                        this.when(has_running_threads, |this| {
                            this.child(
                                Icon::new(IconName::LoadCircle)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted)
                                    .with_rotate_animation(2),
                            )
                        })
                        .when(waiting_thread_count > 0, |this| {
                            let tooltip_text = if waiting_thread_count == 1 {
                                "1 thread is waiting for confirmation".to_string()
                            } else {
                                format!(
                                    "{waiting_thread_count} threads are waiting for confirmation",
                                )
                            };
                            this.child(
                                div()
                                    .id(format!("{id_prefix}waiting-indicator-{ix}"))
                                    .child(
                                        Icon::new(IconName::Warning)
                                            .size(IconSize::XSmall)
                                            .color(Color::Warning),
                                    )
                                    .tooltip(Tooltip::text(tooltip_text)),
                            )
                        })
                        .when(
                            has_notifications && !has_running_threads && waiting_thread_count == 0,
                            |this| {
                                this.child(
                                    Icon::new(IconName::Circle)
                                        .size(IconSize::Small)
                                        .color(Color::Accent),
                                )
                            },
                        )
                    })
                    .when(!has_filter, |this| {
                        this.child(
                            div()
                                .when(!is_focused, |this| this.visible_on_hover(&group_name))
                                .child(
                                    Icon::new(disclosure_icon)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                    }),
            )
            .children(opaque_window.then(|| gradient_overlay()))
            .child(
                h_flex()
                    .children(opaque_window.then(|| gradient_overlay()))
                    .child(
                        h_flex()
                            .gap_px()
                            .pr_1p5()
                            .child(self.render_new_thread_button(
                                ix,
                                id_prefix,
                                key,
                                &group_name,
                                cx,
                            ))
                            .child(self.render_project_header_ellipsis_menu(
                                ix,
                                id_prefix,
                                key,
                                is_active,
                                has_threads,
                                &group_name,
                                cx,
                            ))
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            }),
                    ),
            )
            .on_mouse_down(gpui::MouseButton::Right, {
                let menu_handle = self
                    .project_header_menu_handles
                    .get(&ix)
                    .cloned()
                    .unwrap_or_default();
                move |_, window, cx| {
                    cx.stop_propagation();
                    menu_handle.toggle(window, cx);
                }
            })
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if event.modifiers().secondary(cx) {
                        this.activate_or_open_workspace_for_group(&key_for_focus, window, cx);
                    } else if !this.has_filter_query(cx) {
                        this.toggle_collapse(&key_for_toggle, window, cx);
                    }
                }),
            )
            .block_mouse_except_scroll();

        if !is_collapsed && !has_threads {
            v_flex()
                .w_full()
                .child(header)
                .child(
                    h_flex()
                        .px_2()
                        .pt_1()
                        .pb_2()
                        .gap(px(7.))
                        .child(Icon::new(IconName::Circle).size(IconSize::Small).color(
                            Color::Custom(cx.theme().colors().icon_placeholder.opacity(0.1)),
                        ))
                        .child(
                            Label::new("No threads yet")
                                .size(LabelSize::Small)
                                .color(Color::Placeholder),
                        ),
                )
                .into_any_element()
        } else {
            header.into_any_element()
        }
    }

    fn render_new_thread_button(
        &self,
        ix: usize,
        id_prefix: &str,
        key: &ProjectGroupKey,
        group_name: &SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let focus_handle = self.focus_handle.clone();

        let menu_handle = self
            .project_header_new_thread_menu_handles
            .get(&ix)
            .cloned()
            .unwrap_or_default();
        let is_menu_open = menu_handle.is_deployed();

        let button = IconButton::new(
            SharedString::from(format!("{id_prefix}project-header-new-thread-{ix}")),
            IconName::Plus,
        )
        .when(!is_menu_open && !self.has_filter_query(cx), |button| {
            let color = cx.theme().colors();
            button
                .hover_background(color.element_background)
                .active_background(color.element_active)
        })
        .selected_style(ButtonStyle::Tinted(TintColor::Accent))
        .icon_size(IconSize::Small)
        .when(!is_menu_open, |this| this.visible_on_hover(group_name));

        let open_workspaces = self
            .multi_workspace
            .upgrade()
            .map(|mw| {
                mw.read(cx)
                    .workspaces_for_project_group(key, cx)
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        if open_workspaces.is_empty() {
            let key = key.clone();
            return button
                .tooltip(move |_, cx| {
                    Tooltip::for_action_in("Start New Agent Thread", &NewThread, &focus_handle, cx)
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_group_expanded(&key, true, cx);
                    this.selection = None;
                    if let Some(workspace) = this.workspace_for_group(&key, cx) {
                        this.create_new_entry(&workspace, window, cx);
                    } else {
                        this.open_workspace_and_create_entry(
                            &key,
                            NewEntryTarget::LastCreatedKind,
                            window,
                            cx,
                        );
                    }
                }))
                .into_any_element();
        }

        let this = cx.weak_entity();
        let key = key.clone();

        PopoverMenu::new(SharedString::from(format!(
            "{id_prefix}project-header-new-thread-menu-{ix}"
        )))
        .with_handle(menu_handle)
        .trigger_with_tooltip(button, move |_, cx| {
            Tooltip::for_action_in("Start New Agent Thread", &NewThread, &focus_handle, cx)
        })
        .anchor(gpui::Anchor::TopLeft)
        .on_open(Rc::new({
            let this = this.clone();
            move |_window, cx| {
                this.update(cx, |_sidebar, cx| cx.notify()).ok();
            }
        }))
        .menu(move |window, cx| {
            let this = this.clone();
            let key = key.clone();
            let open_workspaces = open_workspaces.clone();
            let active_workspace = this
                .read_with(cx, |sidebar, cx| {
                    sidebar
                        .multi_workspace
                        .upgrade()
                        .map(|mw| mw.read(cx).workspace().clone())
                })
                .ok()
                .flatten();
            let workspace_labels: Vec<_> = open_workspaces
                .iter()
                .map(|workspace| workspace_menu_worktree_labels(workspace, cx))
                .collect();

            Some(ContextMenu::build(
                window,
                cx,
                move |mut menu, _window, cx| {
                    menu = menu.header("New Thread In…");

                    for (workspace_index, (workspace, labels)) in open_workspaces
                        .iter()
                        .cloned()
                        .zip(workspace_labels.iter().cloned())
                        .enumerate()
                    {
                        let is_active_workspace = active_workspace.as_ref() == Some(&workspace);
                        let tooltip = root_paths_tooltip(&workspace.read(cx).root_paths(cx));
                        menu = menu.custom_entry(
                            move |_window, _cx| {
                                h_flex()
                                    .w_full()
                                    .gap_2()
                                    .justify_between()
                                    .child(
                                        h_flex()
                                            .id(("new-thread-worktree", workspace_index))
                                            .min_w_0()
                                            .gap_1()
                                            .children(labels.iter().enumerate().map(
                                                |(label_ix, label)| {
                                                    h_flex()
                                                        .gap_1()
                                                        .when(label_ix > 0, |this| {
                                                            this.child(Label::new("•").alpha(0.25))
                                                        })
                                                        .child(label.render())
                                                        .into_any_element()
                                                },
                                            ))
                                            .tooltip(Tooltip::text(tooltip.clone())),
                                    )
                                    .when(is_active_workspace, |this| {
                                        this.child(
                                            Icon::new(IconName::Check)
                                                .size(IconSize::Small)
                                                .color(Color::Accent),
                                        )
                                    })
                                    .into_any_element()
                            },
                            {
                                let this = this.clone();
                                let key = key.clone();
                                move |window, cx| {
                                    this.update(cx, |sidebar, cx| {
                                        sidebar.set_group_expanded(&key, true, cx);
                                        sidebar.selection = None;
                                        sidebar.create_new_entry(&workspace, window, cx);
                                    })
                                    .ok();
                                }
                            },
                        );
                    }

                    let base_workspaces = worktree_creation_base_workspaces(
                        &key,
                        active_workspace.as_ref(),
                        &open_workspaces,
                        cx,
                    );
                    let mut has_creation_submenu = false;
                    for (base_workspace, is_named) in base_workspaces {
                        // Only offer worktree creation when the base project can
                        // actually create one; otherwise the submenu would expand to
                        // nothing. Mirrors the picker's `creation_blocked_reason`.
                        let creation_blocked = {
                            let project = base_workspace.read(cx).project().read(cx);
                            project.is_via_collab() || project.repositories(cx).is_empty()
                        };
                        if creation_blocked {
                            continue;
                        }
                        let submenu_label = open_workspaces
                            .iter()
                            .position(|workspace| *workspace == base_workspace)
                            .and_then(|workspace_index| workspace_labels.get(workspace_index))
                            .filter(|_| is_named)
                            .map_or_else(
                                || "Create New Worktree…".to_string(),
                                |labels| {
                                    format!(
                                        "Create New Worktree in {}…",
                                        labels.iter().map(|label| label.text()).join(" • ")
                                    )
                                },
                            );
                        if !has_creation_submenu {
                            menu = menu.separator();
                            has_creation_submenu = true;
                        }
                        let this = this.clone();
                        menu = menu.submenu(submenu_label, {
                            move |mut submenu, _window, submenu_cx| {
                                let project = base_workspace.read(submenu_cx).project().clone();
                                let project_ref = project.read(submenu_cx);
                                let has_multiple_repositories =
                                    project_ref.repositories(submenu_cx).len() > 1;
                                let current_branch =
                                    project_ref.active_repository(submenu_cx).and_then(|repo| {
                                        repo.read(submenu_cx)
                                            .branch
                                            .as_ref()
                                            .map(|branch| branch.name().to_string())
                                    });
                                let default_branch = this
                                    .read_with(submenu_cx, |sidebar, cx| {
                                        sidebar.worktree_default_branch(&base_workspace, cx)
                                    })
                                    .ok()
                                    .flatten();

                                let targets = worktree_create_targets(
                                    has_multiple_repositories,
                                    default_branch,
                                    current_branch.as_deref(),
                                );
                                for target in targets {
                                    let label = format!(
                                        "Based on {}",
                                        target.branch_label(
                                            has_multiple_repositories,
                                            current_branch.as_deref(),
                                        )
                                    );
                                    let branch_target = target.branch_target();
                                    let workspace = base_workspace.clone();
                                    submenu = submenu.entry(label, None, move |window, cx| {
                                        create_worktree_in_workspace(
                                            &workspace,
                                            branch_target.clone(),
                                            window,
                                            cx,
                                        );
                                    });
                                }

                                submenu
                            }
                        });
                    }

                    menu
                },
            ))
        })
        .anchor(gpui::Anchor::TopRight)
        .offset(gpui::Point {
            x: px(0.),
            y: px(1.),
        })
        .into_any_element()
    }

    // Warms `worktree_default_branches` for every open workspace, so the submenu can read the result synchronously when it opens.
    // The cache is keyed by Git identity, not by project group: the Delta checkouts of one group are separate clones with their own refs.
    fn prefetch_worktree_default_branches(&mut self, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let workspaces = multi_workspace
            .read(cx)
            .workspaces()
            .cloned()
            .collect::<Vec<_>>();
        let mut default_branch_keys = HashSet::new();
        for workspace in workspaces {
            let default_branch_key = git_project_group_key(&workspace, cx);
            self.prefetch_worktree_default_branch(&default_branch_key, &workspace, cx);
            default_branch_keys.insert(default_branch_key);
        }
        self.worktree_default_branches
            .retain(|default_branch_key, _| default_branch_keys.contains(default_branch_key));
    }

    fn worktree_default_branch(
        &self,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> Option<RemoteBranchName> {
        match self
            .worktree_default_branches
            .get(&git_project_group_key(workspace, cx))
        {
            Some(DefaultBranchCache::Resolved(branch)) => branch.clone(),
            _ => None,
        }
    }

    fn prefetch_worktree_default_branch(
        &mut self,
        key: &ProjectGroupKey,
        workspace: &Entity<Workspace>,
        cx: &mut Context<Self>,
    ) {
        // Presence of the key means the group is already pending or resolved. The
        // no-repository case is deliberately not inserted so it retries on a
        // later rebuild once the repository has finished loading.
        if self.worktree_default_branches.contains_key(key) {
            return;
        }
        let Some(repository) = workspace.read(cx).project().read(cx).active_repository(cx) else {
            return;
        };
        let request = repository.update(cx, |repository, _| repository.default_branch(true));
        self.worktree_default_branches
            .insert(key.clone(), DefaultBranchCache::Pending);
        let key = key.clone();
        cx.spawn(async move |this, cx| {
            let default_branch = request.await.ok().and_then(Result::ok).flatten();
            let parsed = default_branch.as_deref().and_then(RemoteBranchName::parse);
            this.update(cx, |sidebar, cx| {
                sidebar
                    .worktree_default_branches
                    .insert(key, DefaultBranchCache::Resolved(parsed));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn render_project_header_ellipsis_menu(
        &self,
        ix: usize,
        id_prefix: &str,
        project_group_key: &ProjectGroupKey,
        is_active: bool,
        has_threads: bool,
        group_name: &SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let multi_workspace = self.multi_workspace.clone();
        let project_group_key = project_group_key.clone();

        let show_multi_project_entries = multi_workspace
            .read_with(cx, |mw, _| {
                project_group_key.host().is_none() && mw.project_group_keys().len() >= 2
            })
            .unwrap_or(false);

        let this = cx.weak_entity();

        let trigger_id = SharedString::from(format!("{id_prefix}-ellipsis-menu-{ix}"));
        let menu_handle = self
            .project_header_menu_handles
            .get(&ix)
            .cloned()
            .unwrap_or_default();
        let is_menu_open = menu_handle.is_deployed();

        PopoverMenu::new(format!("{id_prefix}project-header-menu-{ix}"))
            .with_handle(menu_handle)
            .trigger(
                IconButton::new(trigger_id, IconName::Ellipsis)
                    .when(!is_menu_open && !self.has_filter_query(cx), |button| {
                        let color = cx.theme().colors();
                        button
                            .hover_background(color.element_background)
                            .active_background(color.element_active)
                    })
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .icon_size(IconSize::Small)
                    .when(!is_menu_open, |el| el.visible_on_hover(group_name)),
            )
            .on_open(Rc::new({
                let this = this.clone();
                move |_window, cx| {
                    this.update(cx, |_, cx| cx.notify()).ok();
                }
            }))
            .menu(move |window, cx| {
                let multi_workspace = multi_workspace.clone();
                let project_group_key = project_group_key.clone();
                let this_for_menu = this.clone();

                let open_workspaces = multi_workspace
                    .read_with(cx, |multi_workspace, cx| {
                        multi_workspace
                            .workspaces_for_project_group(&project_group_key, cx)
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();

                // Compute reorder state at menu-open time so it reflects the
                // most recent group ordering.
                let (group_index, total_groups) = multi_workspace
                    .read_with(cx, |mw, _| {
                        let keys = mw.project_group_keys();
                        let index = keys.iter().position(|k| k == &project_group_key);
                        (index, keys.len())
                    })
                    .unwrap_or((None, 0));
                let show_reorder_entries = total_groups >= 2;
                let can_move_up = group_index.is_some_and(|i| i > 0);
                let can_move_down = group_index.is_some_and(|i| i + 1 < total_groups);

                let active_workspace = multi_workspace
                    .read_with(cx, |multi_workspace, _cx| {
                        multi_workspace.workspace().clone()
                    })
                    .ok();
                let workspace_labels: Vec<_> = open_workspaces
                    .iter()
                    .map(|workspace| workspace_menu_worktree_labels(workspace, cx))
                    .collect();
                let workspace_is_active: Vec<_> = open_workspaces
                    .iter()
                    .map(|workspace| active_workspace.as_ref() == Some(workspace))
                    .collect();

                let menu =
                    ContextMenu::build_persistent(window, cx, move |menu, _window, menu_cx| {
                        let menu = menu.end_slot_action(Box::new(menu::SecondaryConfirm));
                        let weak_menu = menu_cx.weak_entity();

                        let menu = menu.when(show_multi_project_entries, |this| {
                            this.entry(
                                "Open Project in New Window",
                                Some(Box::new(workspace::MoveProjectToNewWindow)),
                                {
                                    let project_group_key = project_group_key.clone();
                                    let multi_workspace = multi_workspace.clone();
                                    move |window, cx| {
                                        multi_workspace
                                            .update(cx, |multi_workspace, cx| {
                                                multi_workspace
                                                    .open_project_group_in_new_window(
                                                        &project_group_key,
                                                        window,
                                                        cx,
                                                    )
                                                    .detach_and_log_err(cx);
                                            })
                                            .ok();
                                    }
                                },
                            )
                        });

                        let menu = menu
                            .custom_entry(
                                {
                                    move |_window, cx| {
                                        let action = h_flex()
                                            .opacity(0.6)
                                            .children(render_modifiers(
                                                &Modifiers::secondary_key(cx),
                                                PlatformStyle::platform(),
                                                None,
                                                Some(TextSize::Default.rems(cx).into()),
                                                false,
                                            ))
                                            .child(Label::new("-click").color(Color::Muted));

                                        let label = if has_threads {
                                            "Focus Last Project"
                                        } else {
                                            "Focus Project"
                                        };

                                        h_flex()
                                            .w_full()
                                            .justify_between()
                                            .gap_4()
                                            .child(
                                                Label::new(label)
                                                    .when(is_active, |s| s.color(Color::Disabled)),
                                            )
                                            .child(action)
                                            .into_any_element()
                                    }
                                },
                                {
                                    let project_group_key = project_group_key.clone();
                                    let this = this_for_menu.clone();
                                    move |window, cx| {
                                        if is_active {
                                            return;
                                        }
                                        this.update(cx, |sidebar, cx| {
                                            sidebar.activate_or_open_workspace_for_group(
                                                &project_group_key,
                                                window,
                                                cx,
                                            );
                                        })
                                        .ok();
                                    }
                                },
                            )
                            .selectable(!is_active);

                        let menu = if open_workspaces.is_empty() {
                            menu
                        } else {
                            let mut menu = menu.separator().header("Open Worktrees");

                            for (
                                workspace_index,
                                ((workspace, workspace_label), is_active_workspace),
                            ) in open_workspaces
                                .iter()
                                .cloned()
                                .zip(workspace_labels.iter().cloned())
                                .zip(workspace_is_active.iter().copied())
                                .enumerate()
                            {
                                let activate_multi_workspace = multi_workspace.clone();
                                let close_multi_workspace = multi_workspace.clone();
                                let activate_weak_menu = weak_menu.clone();
                                let close_weak_menu = weak_menu.clone();
                                let activate_workspace = workspace.clone();
                                let tooltip = root_paths_tooltip(
                                    &workspace.read(menu_cx).root_paths(menu_cx),
                                );

                                menu = menu.custom_entry(
                                    move |_window, _cx| {
                                        let close_multi_workspace = close_multi_workspace.clone();
                                        let close_weak_menu = close_weak_menu.clone();
                                        let close_workspace = workspace.clone();
                                        let row_group_name = SharedString::from(format!(
                                            "workspace-menu-row-{workspace_index}"
                                        ));

                                        h_flex()
                                            .group(&row_group_name)
                                            .w_full()
                                            .gap_2()
                                            .justify_between()
                                            .child(
                                                h_flex()
                                                    .id(("open-worktree", workspace_index))
                                                    .min_w_0()
                                                    .gap_1()
                                                    .children(
                                                        workspace_label.iter().enumerate().map(
                                                            |(label_ix, label)| {
                                                                h_flex()
                                                                    .gap_1()
                                                                    .when(label_ix > 0, |this| {
                                                                        this.child(
                                                                            Label::new("•")
                                                                                .alpha(0.25),
                                                                        )
                                                                    })
                                                                    .child(label.render())
                                                                    .into_any_element()
                                                            },
                                                        ),
                                                    )
                                                    .tooltip(Tooltip::text(tooltip.clone())),
                                            )
                                            .when(is_active_workspace, |this| {
                                                this.pr_1().child(
                                                    Icon::new(IconName::Check)
                                                        .size(IconSize::Small)
                                                        .color(Color::Accent),
                                                )
                                            })
                                            .when(!is_active_workspace, |this| {
                                                let close_multi_workspace =
                                                    close_multi_workspace.clone();
                                                let close_weak_menu = close_weak_menu.clone();
                                                let close_workspace = close_workspace.clone();

                                                this.child(
                                                    IconButton::new(
                                                        ("close-workspace", workspace_index),
                                                        IconName::Close,
                                                    )
                                                    .icon_size(IconSize::Small)
                                                    .visible_on_hover(&row_group_name)
                                                    .tooltip(Tooltip::text("Close Worktree"))
                                                    .on_click(move |_, window, cx| {
                                                        cx.stop_propagation();
                                                        window.prevent_default();
                                                        close_multi_workspace
                                                            .update(cx, |multi_workspace, cx| {
                                                                multi_workspace
                                                                    .remove(
                                                                        [close_workspace.clone()],
                                                                        RemovalIntent::CloseProject,
                                                                        window,
                                                                        cx,
                                                                    )
                                                                    .detach_and_log_err(cx);
                                                            })
                                                            .ok();
                                                        close_weak_menu
                                                            .update(cx, |_, cx| {
                                                                cx.emit(DismissEvent)
                                                            })
                                                            .ok();
                                                    }),
                                                )
                                            })
                                            .into_any_element()
                                    },
                                    move |window, cx| {
                                        activate_multi_workspace
                                            .update(cx, |multi_workspace, cx| {
                                                multi_workspace.activate(
                                                    activate_workspace.clone(),
                                                    None,
                                                    window,
                                                    cx,
                                                );
                                            })
                                            .ok();
                                        defer_menu_dismissal(&activate_weak_menu, window, cx);
                                    },
                                );
                            }

                            let shows_worktree_picker = multi_workspace
                                .read_with(menu_cx, |multi_workspace, cx| {
                                    worktree_picker_workspace(
                                        multi_workspace,
                                        &project_group_key,
                                        cx,
                                    )
                                    .is_some()
                                })
                                .unwrap_or(false);
                            if shows_worktree_picker {
                                let multi_workspace = multi_workspace.clone();
                                let project_group_key = project_group_key.clone();
                                let weak_menu = weak_menu.clone();
                                menu = menu.separator();
                                menu = menu.entry("Switch Worktree…", None, move |window, cx| {
                                    let multi_workspace = multi_workspace.clone();
                                    let project_group_key = project_group_key.clone();
                                    let weak_menu = weak_menu.clone();
                                    window.defer(cx, move |window, cx| {
                                        weak_menu.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
                                        window.defer(cx, move |window, cx| {
                                            open_worktree_picker(
                                                &multi_workspace,
                                                &project_group_key,
                                                window,
                                                cx,
                                            );
                                        });
                                    });
                                });
                            }

                            menu
                        };

                        let menu = menu.when(show_reorder_entries, |this| {
                            let move_up_multi_workspace = multi_workspace.clone();
                            let move_up_key = project_group_key.clone();
                            let move_up_weak_menu = weak_menu.clone();
                            let move_down_multi_workspace = multi_workspace.clone();
                            let move_down_key = project_group_key.clone();
                            let move_down_weak_menu = weak_menu.clone();

                            this.separator()
                                .item(
                                    ContextMenuEntry::new("Move Up")
                                        .action(Box::new(MoveProjectUp))
                                        .disabled(!can_move_up)
                                        .handler(move |window, cx| {
                                            move_up_multi_workspace
                                                .update(cx, |mw, cx| {
                                                    mw.move_project_group_up(&move_up_key, cx);
                                                })
                                                .ok();
                                            defer_menu_dismissal(&move_up_weak_menu, window, cx);
                                        }),
                                )
                                .item(
                                    ContextMenuEntry::new("Move Down")
                                        .action(Box::new(MoveProjectDown))
                                        .disabled(!can_move_down)
                                        .handler(move |window, cx| {
                                            move_down_multi_workspace
                                                .update(cx, |mw, cx| {
                                                    mw.move_project_group_down(&move_down_key, cx);
                                                })
                                                .ok();
                                            defer_menu_dismissal(&move_down_weak_menu, window, cx);
                                        }),
                                )
                        });

                        let project_group_key = project_group_key.clone();
                        let remove_multi_workspace = multi_workspace.clone();
                        menu.separator().entry("Remove", None, move |window, cx| {
                            remove_multi_workspace
                                .update(cx, |multi_workspace, cx| {
                                    multi_workspace
                                        .remove_project_group(&project_group_key, window, cx)
                                        .detach_and_log_err(cx);
                                })
                                .ok();
                            defer_menu_dismissal(&weak_menu, window, cx);
                        })
                    });

                let this = this.clone();

                window
                    .subscribe(&menu, cx, move |_, _: &gpui::DismissEvent, _window, cx| {
                        this.update(cx, |_, cx| cx.notify()).ok();
                    })
                    .detach();

                Some(menu)
            })
            .anchor(gpui::Anchor::TopRight)
            .offset(gpui::Point {
                x: px(0.),
                y: px(1.),
            })
            .into_any_element()
    }

    fn render_sticky_header(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let scroll_top = self.list_state.logical_scroll_top();

        let &header_idx = self
            .contents
            .project_header_indices
            .iter()
            .rev()
            .find(|&&idx| idx <= scroll_top.item_ix)?;

        let needs_sticky = header_idx < scroll_top.item_ix
            || (header_idx == scroll_top.item_ix && scroll_top.offset_in_item > px(0.));

        if !needs_sticky {
            return None;
        }

        let ListEntry::ProjectHeader {
            key,
            label,
            highlight_positions,
            has_running_threads,
            waiting_thread_count,
            has_notifications,
            is_active,
            has_threads,
        } = self.contents.entries.get(header_idx)?
        else {
            return None;
        };

        let is_focused = self.focus_handle.is_focused(window);
        let is_selected = is_focused && self.selection == Some(header_idx);

        let header_element = self.render_project_header(
            header_idx,
            true,
            key,
            &label,
            &highlight_positions,
            *has_running_threads,
            *waiting_thread_count,
            *has_notifications,
            *is_active,
            is_selected,
            *has_threads,
            cx,
        );

        let top_offset = self
            .contents
            .project_header_indices
            .iter()
            .find(|&&idx| idx > header_idx)
            .and_then(|&next_idx| {
                let bounds = self.list_state.bounds_for_item(next_idx)?;
                let viewport = self.list_state.viewport_bounds();
                let y_in_viewport = bounds.origin.y - viewport.origin.y;
                let header_height = bounds.size.height;
                (y_in_viewport < header_height).then_some(y_in_viewport - header_height)
            })
            .unwrap_or(px(0.));

        let color = cx.theme().colors();
        let background = sidebar_row_background(cx);

        let element = v_flex()
            .absolute()
            .top(top_offset)
            .left_0()
            .w_full()
            .bg(background)
            .border_b_1()
            .border_color(color.border.opacity(0.5))
            .child(header_element)
            .shadow_sm()
            .into_any_element();

        Some(element)
    }

    fn toggle_collapse(
        &mut self,
        project_group_key: &ProjectGroupKey,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_collapsed = self.is_group_collapsed(project_group_key, cx);
        self.set_group_expanded(project_group_key, is_collapsed, cx);
        self.update_entries(cx);
    }

    fn dispatch_context(&self, window: &Window, cx: &Context<Self>) -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults(cx.platform_info().os);
        dispatch_context.add("ThreadsSidebar");
        // The devices view has no list to navigate, and instances opened with the + button
        // sit inside this one in the dispatch path, so their emulator screens need `menu`
        // gone here as well.
        if self.android_screen_focus.is_focused(window) || matches!(self.view, SidebarView::Devices)
        {
            // Bindings match against every context in the dispatch path, so
            // leaving `menu` here would let it swallow the arrow keys, enter
            // and escape before they reach the emulator's key handler.
            return dispatch_context;
        }
        dispatch_context.add("menu");

        let is_archived_search_focused = matches!(&self.view, SidebarView::Archive(archive) if archive.read(cx).is_filter_editor_focused(window, cx));

        let is_renaming = self.rename_editor.focus_handle(cx).is_focused(window);

        let identifier = if self.filter_editor.focus_handle(cx).is_focused(window)
            || is_archived_search_focused
        {
            "searching"
        } else if is_renaming {
            "editing"
        } else {
            "not_searching"
        };

        dispatch_context.add(identifier);
        dispatch_context
    }

    fn focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The filter editor is not part of the devices view, so focus has nowhere to go.
        if !self.focus_handle.is_focused(window) || matches!(self.view, SidebarView::Devices) {
            return;
        }

        if let SidebarView::Archive(archive) = &self.view {
            let has_selection = archive.read(cx).has_selection();
            if !has_selection {
                archive.update(cx, |view, cx| view.focus_filter_editor(window, cx));
            }
        } else if self.selection.is_none() {
            self.filter_editor.focus_handle(cx).focus(window, cx);
        }
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.rename_target.is_some() {
            self.finish_entry_rename(window, cx);
            return;
        }

        if self.filter_editor.read(cx).is_focused(window) {
            if self.reset_filter_editor_text(window, cx) {
                self.selection = None;
                self.update_entries(cx);
                return;
            }

            if self.selection.is_none() {
                self.select_first_entry();
            }
            if self.selection.is_some() {
                self.focus_handle.focus(window, cx);
                cx.notify();
            }
            return;
        }

        if self.reset_filter_editor_text(window, cx) {
            self.update_entries(cx);
        } else if self.agent_filter.is_some() {
            self.set_agent_filter(None, cx);
        } else {
            self.selection = None;
            self.filter_editor.focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    fn focus_sidebar_filter(
        &mut self,
        _: &FocusSidebarFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = None;
        if let SidebarView::Archive(archive) = &self.view {
            archive.update(cx, |view, cx| {
                view.clear_selection();
                view.focus_filter_editor(window, cx);
            });
        } else {
            self.filter_editor.focus_handle(cx).focus(window, cx);
        }

        cx.notify();
    }

    fn reset_filter_editor_text(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.filter_editor.update(cx, |editor, cx| {
            if editor.buffer().read(cx).len(cx).0 > 0 {
                editor.set_text("", window, cx);
                true
            } else {
                false
            }
        })
    }

    fn has_filter_query(&self, cx: &App) -> bool {
        !self.filter_editor.read(cx).text(cx).is_empty()
    }

    fn start_renaming_entry(
        &mut self,
        ix: usize,
        target: RenameTarget,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.rename_target == Some(target) {
            self.rename_editor.update(cx, |editor, cx| {
                editor.select_all(&editor::actions::SelectAll, window, cx);
                editor.focus_handle(cx).focus(window, cx);
            });
            return;
        }
        if self.rename_target.is_some() {
            self.finish_entry_rename(window, cx);
        }

        self.selection = Some(ix);
        self.rename_target = Some(target);
        self.suppress_next_rename_edit = true;
        self.list_state.scroll_to_reveal_item(ix);
        self.rename_editor.update(cx, |editor, cx| {
            editor.set_text(title, window, cx);
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    fn handle_rename_editor_event(
        &mut self,
        title_editor: &Entity<Editor>,
        event: &editor::EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            editor::EditorEvent::BufferEdited => {
                if self.suppress_next_rename_edit {
                    self.suppress_next_rename_edit = false;
                    return;
                }
                if !title_editor.read(cx).is_focused(window) {
                    return;
                }
                let new_title = title_editor.read(cx).text(cx);
                let Some(target) = self.rename_target else {
                    return;
                };
                if matches!(target, RenameTarget::Thread(_)) && new_title.is_empty() {
                    return;
                }
                let new_title = SharedString::from(new_title);
                match target {
                    RenameTarget::Thread(thread_id) => {
                        self.apply_thread_rename(thread_id, new_title, window, cx);
                    }
                    RenameTarget::Terminal(terminal_id) => {
                        self.apply_terminal_rename(terminal_id, new_title, cx);
                    }
                }
            }
            editor::EditorEvent::Blurred => {
                self.finish_entry_rename(window, cx);
            }
            _ => {}
        }
    }

    /// Thread context notes live in each thread's project; the store only reads folders it was
    /// asked to watch, so the sidebar asks for every project that has a listed thread.
    fn watch_thread_context_notes(&mut self, cx: &mut Context<Self>) {
        let roots: HashSet<PathBuf> = self
            .contents
            .entries
            .iter()
            .filter_map(|entry| match entry {
                ListEntry::Thread(thread) => thread
                    .metadata
                    .main_worktree_paths()
                    .paths()
                    .first()
                    .cloned(),
                _ => None,
            })
            .collect();
        if roots.is_empty() {
            return;
        }
        let store = notes::NotesStore::global(cx);
        if !self.observing_notes {
            self.observing_notes = true;
            cx.observe(&store, |_, _, cx| cx.notify()).detach();
        }
        store.update(cx, |store, cx| {
            for root in roots {
                store.watch_project(root, cx);
            }
        });
    }

    fn open_thread_context_editor(
        &mut self,
        metadata: &ThreadMetadata,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let main_root = metadata.main_worktree_paths().paths().first().cloned();
        let scope = match &main_root {
            Some(root) => notes::NoteScope::Project(root.clone()),
            None => notes::NoteScope::Global,
        };
        let subtitle: SharedString = main_root
            .as_ref()
            .and_then(|root| root.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
            .into();
        let thread_id = metadata.thread_id;
        let sidebar = cx.entity().downgrade();
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, move |window, cx| {
                notes::ThreadContextEditor::new(
                    thread_id.to_key_string(),
                    scope,
                    title,
                    subtitle,
                    move |new_title, window, cx| {
                        sidebar
                            .update(cx, |sidebar, cx| {
                                sidebar.apply_thread_rename(thread_id, new_title, window, cx)
                            })
                            .log_err();
                    },
                    window,
                    cx,
                )
            });
        });
    }

    fn apply_thread_rename(
        &mut self,
        thread_id: ThreadId,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut found = false;
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            let workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();
            for workspace in workspaces {
                if let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                    if let Some(view) = agent_panel
                        .read(cx)
                        .conversation_view_for_id(&thread_id, cx)
                        && let Some(thread_view) = view.read(cx).root_thread_view()
                    {
                        thread_view.update(cx, |thread_view, cx| {
                            thread_view.rename(title.clone(), window, cx);
                        });
                        found = true;
                    }
                }
            }
        }

        if !found {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.set_title_override(thread_id, title, cx);
            });
        }
    }

    fn apply_terminal_rename(
        &mut self,
        terminal_id: TerminalId,
        title: SharedString,
        cx: &mut Context<Self>,
    ) {
        let mut found = false;
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            let workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();
            for workspace in workspaces {
                if let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx)
                    && agent_panel.update(cx, |agent_panel, cx| {
                        agent_panel.rename_terminal(terminal_id, title.clone(), cx)
                    })
                {
                    found = true;
                }
            }
        }

        if !found {
            TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.rename_terminal(terminal_id, title, cx);
            });
        }
    }

    fn finish_entry_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.rename_target.take().is_none() {
            return false;
        }
        self.focus_handle.focus(window, cx);
        self.update_entries(cx);
        true
    }

    fn editor_move_down(&mut self, _: &MoveDown, window: &mut Window, cx: &mut Context<Self>) {
        self.select_next(&SelectNext, window, cx);
        if self.selection.is_some() {
            self.focus_handle.focus(window, cx);
        }
    }

    fn editor_move_up(&mut self, _: &MoveUp, window: &mut Window, cx: &mut Context<Self>) {
        self.select_previous(&SelectPrevious, window, cx);
        if self.selection.is_some() {
            self.focus_handle.focus(window, cx);
        }
    }

    fn editor_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selection.is_none() {
            self.select_next(&SelectNext, window, cx);
        }
        if self.selection.is_some() {
            self.focus_handle.focus(window, cx);
        }
    }

    fn select_next(&mut self, _: &SelectNext, _window: &mut Window, cx: &mut Context<Self>) {
        let next = match self.selection {
            Some(ix) if ix + 1 < self.contents.entries.len() => ix + 1,
            Some(_) if !self.contents.entries.is_empty() => 0,
            None if !self.contents.entries.is_empty() => 0,
            _ => return,
        };
        self.selection = Some(next);
        self.list_state.scroll_to_reveal_item(next);
        cx.notify();
    }

    fn select_previous(&mut self, _: &SelectPrevious, window: &mut Window, cx: &mut Context<Self>) {
        match self.selection {
            Some(0) => {
                self.selection = None;
                self.filter_editor.focus_handle(cx).focus(window, cx);
                cx.notify();
            }
            Some(ix) => {
                self.selection = Some(ix - 1);
                self.list_state.scroll_to_reveal_item(ix - 1);
                cx.notify();
            }
            None if !self.contents.entries.is_empty() => {
                let last = self.contents.entries.len() - 1;
                self.selection = Some(last);
                self.list_state.scroll_to_reveal_item(last);
                cx.notify();
            }
            None => {}
        }
    }

    fn select_first(&mut self, _: &SelectFirst, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.contents.entries.is_empty() {
            self.selection = Some(0);
            self.list_state.scroll_to_reveal_item(0);
            cx.notify();
        }
    }

    fn select_last(&mut self, _: &SelectLast, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(last) = self.contents.entries.len().checked_sub(1) {
            self.selection = Some(last);
            self.list_state.scroll_to_reveal_item(last);
            cx.notify();
        }
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.finish_entry_rename(window, cx) {
            return;
        }

        let Some(ix) = self.selection else { return };
        let Some(entry) = self.contents.entries.get(ix) else {
            return;
        };

        match entry {
            ListEntry::ProjectHeader { key, .. } => {
                let key = key.clone();
                self.toggle_collapse(&key, window, cx);
            }
            ListEntry::Thread(thread) => {
                let metadata = thread.metadata.clone();
                match &thread.workspace {
                    ThreadEntryWorkspace::Open(workspace) => {
                        let workspace = workspace.clone();
                        self.activate_thread(metadata, &workspace, false, window, cx);
                    }
                    ThreadEntryWorkspace::Closed {
                        folder_paths,
                        project_group_key,
                    } => {
                        let folder_paths = folder_paths.clone();
                        let project_group_key = project_group_key.clone();
                        self.open_workspace_and_activate_thread(
                            metadata,
                            folder_paths,
                            &project_group_key,
                            window,
                            cx,
                        );
                    }
                }
            }
            ListEntry::Terminal(terminal) => {
                let metadata = terminal.metadata.clone();
                let workspace = terminal.workspace.clone();
                self.activate_terminal_entry(metadata, workspace, false, window, cx);
            }
        }
    }

    fn load_agent_thread_in_workspace(
        workspace: &Entity<Workspace>,
        metadata: &ThreadMetadata,
        focus: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let load_thread = |agent_panel: Entity<AgentPanel>,
                           metadata: &ThreadMetadata,
                           focus: bool,
                           window: &mut Window,
                           cx: &mut App| {
            agent_panel.update(cx, |panel, cx| {
                panel.load_agent_thread(
                    Agent::from(metadata.agent_id.clone()),
                    metadata.thread_id,
                    Some(metadata.folder_paths().clone()),
                    metadata.title.clone(),
                    focus,
                    AgentThreadSource::Sidebar,
                    window,
                    cx,
                );
            });
        };

        let mut existing_panel = None;
        workspace.update(cx, |workspace, cx| {
            if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                existing_panel = Some(panel);
            }
        });

        if let Some(agent_panel) = existing_panel {
            load_thread(agent_panel, metadata, focus, window, cx);
            workspace.update(cx, |workspace, cx| {
                if focus {
                    workspace.focus_panel::<AgentPanel>(window, cx);
                } else {
                    workspace.reveal_panel::<AgentPanel>(window, cx);
                }
            });
            return;
        }

        let workspace = workspace.downgrade();
        let metadata = metadata.clone();
        let mut async_window_cx = window.to_async(cx);
        cx.spawn(async move |_cx| {
            let panel = AgentPanel::load(workspace.clone(), async_window_cx.clone()).await?;

            workspace.update_in(&mut async_window_cx, |workspace, window, cx| {
                let panel = workspace.panel::<AgentPanel>(cx).unwrap_or_else(|| {
                    workspace.add_panel(panel.clone(), window, cx);
                    panel.clone()
                });
                load_thread(panel, &metadata, focus, window, cx);
                if focus {
                    workspace.focus_panel::<AgentPanel>(window, cx);
                } else {
                    workspace.reveal_panel::<AgentPanel>(window, cx);
                }
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn open_closed_native_thread_as_markdown(
        session_id: &acp::SessionId,
        title: Option<SharedString>,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let thread_store = ThreadStore::global(cx);
        let load_task =
            thread_store.update(cx, |store, cx| store.load_thread(session_id.clone(), cx));

        let thread_title = title
            .map(|t| t.to_string())
            .unwrap_or_else(|| DEFAULT_THREAD_TITLE.to_string());

        let workspace = workspace.clone();

        window
            .spawn(cx, async move |cx| {
                let db_thread = load_task.await?;
                let Some(db_thread) = db_thread else {
                    anyhow::bail!("Thread not found in database");
                };

                let markdown = db_thread.to_markdown();

                cx.update(|window, cx| {
                    agent_ui::open_markdown_in_workspace(
                        thread_title,
                        markdown,
                        workspace,
                        window,
                        cx,
                    )
                })?
                .await
            })
            .detach_and_log_err(cx);
    }

    fn show_thread_title_toast(workspace: Entity<Workspace>, message: &'static str, cx: &mut App) {
        workspace.update(cx, |workspace, cx| {
            let toast = StatusToast::new(message, cx, |this, _cx| {
                this.icon(
                    Icon::new(IconName::Warning)
                        .size(IconSize::Small)
                        .color(Color::Warning),
                )
                .dismiss_button(true)
            });
            workspace.toggle_status_toast(toast, cx);
        });
    }

    fn show_no_thread_summary_model_toast(workspace: Entity<Workspace>, cx: &mut App) {
        Self::show_thread_title_toast(
            workspace,
            "No model is configured for summarizing thread titles.",
            cx,
        );
    }

    fn regenerate_thread_title(
        &mut self,
        session_id: &acp::SessionId,
        thread_id: ThreadId,
        folder_paths: PathList,
        thread_workspace: Option<Entity<Workspace>>,
        cx: &mut Context<Self>,
    ) {
        if let Some(panel) = thread_workspace
            .as_ref()
            .and_then(|w| w.read(cx).panel::<AgentPanel>(cx))
        {
            match panel.update(cx, |panel, cx| panel.regenerate_thread_title(thread_id, cx)) {
                ThreadTitleRegenerationResult::Started
                | ThreadTitleRegenerationResult::AlreadyGenerating => return,
                ThreadTitleRegenerationResult::NoModel => {
                    if let Some(workspace) = self.active_workspace(cx) {
                        Self::show_no_thread_summary_model_toast(workspace, cx);
                    }
                    return;
                }
                ThreadTitleRegenerationResult::NotOpen => {}
            }
        }

        let Some(model) = LanguageModelRegistry::read_global(cx).thread_summary_model(cx) else {
            if let Some(workspace) = self.active_workspace(cx) {
                Self::show_no_thread_summary_model_toast(workspace, cx);
            }
            return;
        };

        if !self.regenerating_titles.insert(thread_id) {
            return;
        }

        let temperature = AgentSettings::temperature_for_model(&model, cx);

        let thread_store = ThreadStore::global(cx);
        let load_task =
            thread_store.update(cx, |store, cx| store.load_thread(session_id.clone(), cx));
        let session_id = session_id.clone();

        cx.notify();

        cx.spawn(async move |this, cx| {
            let result: anyhow::Result<SharedString> = async {
                let Some(db_thread) = load_task.await? else {
                    anyhow::bail!("Thread not found in database");
                };

                let request = agent::build_thread_title_request(
                    &session_id,
                    &db_thread.messages,
                    temperature,
                );
                let title =
                    SharedString::from(agent::stream_thread_title(model, request, cx).await?);

                let Some(mut db_thread) = thread_store
                    .update(cx, |store, cx| store.load_thread(session_id.clone(), cx))
                    .await?
                else {
                    anyhow::bail!("Thread not found in database");
                };
                db_thread.title = title.clone();

                thread_store
                    .update(cx, |store, cx| {
                        store.save_thread(session_id, db_thread, folder_paths, cx)
                    })
                    .await?;

                anyhow::Ok(title)
            }
            .await;

            this.update(cx, |this, cx| {
                this.regenerating_titles.remove(&thread_id);
                match &result {
                    Ok(title) => {
                        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                            store.set_generated_title(thread_id, title.clone(), cx);
                        });
                    }
                    Err(_) => {
                        if let Some(workspace) = this.active_workspace(cx) {
                            Self::show_thread_title_toast(
                                workspace,
                                "Failed to regenerate thread title.",
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            })
            .ok();

            result.map(|_| ())
        })
        .detach_and_log_err(cx);
    }

    fn is_thread_active_in_workspace(
        &self,
        thread_id: &ThreadId,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> bool {
        self.active_workspace(cx).as_ref() == Some(workspace)
            && self.active_entry.as_ref().is_some_and(|entry| {
                entry.is_active_thread(thread_id) && entry.workspace() == workspace
            })
    }

    fn activate_thread_locally(
        &mut self,
        metadata: &ThreadMetadata,
        workspace: &Entity<Workspace>,
        retain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        if self.is_thread_active_in_workspace(&metadata.thread_id, workspace, cx) {
            workspace.update(cx, |workspace, cx| {
                workspace.focus_panel::<AgentPanel>(window, cx);
            });
            return;
        }

        // Set active_entry eagerly so the sidebar highlight updates
        // immediately, rather than waiting for a deferred AgentPanel
        // event which can race with ActiveWorkspaceChanged clearing it.
        self.active_entry = Some(ActiveEntry::Thread {
            thread_id: metadata.thread_id,
            session_id: metadata.session_id.clone(),
            workspace: workspace.clone(),
        });
        self.record_thread_access(&metadata.thread_id);
        self.pending_thread_activation = Some(metadata.thread_id);

        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.activate(workspace.clone(), None, window, cx);
            if retain {
                multi_workspace.retain_active_workspace(cx);
            }
        });

        Self::load_agent_thread_in_workspace(workspace, metadata, true, window, cx);

        self.update_entries(cx);
    }

    fn activate_thread_in_other_window(
        &self,
        metadata: ThreadMetadata,
        workspace: Entity<Workspace>,
        target_window: WindowHandle<MultiWorkspace>,
        cx: &mut Context<Self>,
    ) {
        let target_session_id = metadata.session_id.clone();
        let metadata_thread_id = metadata.thread_id;

        let activated = target_window
            .update(cx, |multi_workspace, window, cx| {
                window.activate_window();
                multi_workspace.activate(workspace.clone(), None, window, cx);
                Self::load_agent_thread_in_workspace(&workspace, &metadata, true, window, cx);
            })
            .log_err()
            .is_some();

        if activated {
            if let Some(target_sidebar) = target_window
                .read(cx)
                .ok()
                .and_then(|multi_workspace| {
                    multi_workspace.sidebar().map(|sidebar| sidebar.to_any())
                })
                .and_then(|sidebar| sidebar.downcast::<Self>().ok())
            {
                target_sidebar.update(cx, |sidebar, cx| {
                    sidebar.pending_thread_activation = Some(metadata_thread_id);
                    sidebar.active_entry = Some(ActiveEntry::Thread {
                        thread_id: metadata_thread_id,
                        session_id: target_session_id,
                        workspace,
                    });
                    sidebar.record_thread_access(&metadata_thread_id);
                    sidebar.update_entries(cx);
                });
            }
        }
    }

    fn activate_thread(
        &mut self,
        metadata: ThreadMetadata,
        workspace: &Entity<Workspace>,
        retain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .multi_workspace
            .upgrade()
            .is_some_and(|multi_workspace| {
                multi_workspace
                    .read(cx)
                    .workspaces()
                    .any(|candidate| candidate == workspace)
            })
        {
            self.activate_thread_locally(&metadata, &workspace, retain, window, cx);
            return;
        }

        let Some(target_window) = cx
            .windows()
            .into_iter()
            .filter_map(|window| window.downcast::<MultiWorkspace>())
            .find(|window| {
                window.read(cx).is_ok_and(|multi_workspace| {
                    multi_workspace
                        .workspaces()
                        .any(|candidate| candidate == workspace)
                })
            })
        else {
            return;
        };

        self.activate_thread_in_other_window(metadata, workspace.clone(), target_window, cx);
    }

    fn open_workspace_and_activate_thread(
        &mut self,
        metadata: ThreadMetadata,
        folder_paths: PathList,
        project_group_key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let pending_thread_id = metadata.thread_id;
        // Mark the pending thread activation so rebuild_contents
        // preserves the Thread active_entry during loading and
        // reconciliation cannot synthesize an empty fallback draft.
        self.pending_thread_activation = Some(pending_thread_id);

        let host = project_group_key.host().cloned();
        let provisional_key = Some(project_group_key.clone());
        let active_workspace = multi_workspace.read(cx).workspace().clone();
        let modal_workspace = active_workspace.clone();

        let open_task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                folder_paths,
                host,
                provisional_key,
                |options, window, cx| connect_remote(active_workspace, options, window, cx),
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = open_task.await;
            // Dismiss the modal as soon as the open attempt completes so
            // failures or cancellations do not leave a stale connection modal behind.
            remote_connection::dismiss_connection_modal(&modal_workspace, cx);

            if result.is_err() {
                this.update(cx, |this, _cx| {
                    if this.pending_thread_activation == Some(pending_thread_id) {
                        this.pending_thread_activation = None;
                    }
                })
                .ok();
            }

            let workspace = result?;
            this.update_in(cx, |this, window, cx| {
                this.activate_thread(metadata, &workspace, false, window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn find_open_workspace_for_thread(
        &self,
        thread: &ThreadMetadata,
        cx: &App,
    ) -> Option<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
        cx.windows()
            .into_iter()
            .filter_map(|window| window.downcast::<MultiWorkspace>())
            .find_map(|window| {
                let workspace = find_workspace_for_thread(window.read(cx).ok()?, thread, cx)?;

                Some((window, workspace))
            })
    }

    fn open_thread_from_archive(
        &mut self,
        metadata: ThreadMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread_id = metadata.thread_id;
        let weak_archive_view = match &self.view {
            SidebarView::Archive(view) => Some(view.downgrade()),
            _ => None,
        };

        if metadata.folder_paths().paths().is_empty() {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| store.unarchive(thread_id, cx));

            let active_workspace = self
                .multi_workspace
                .upgrade()
                .map(|w| w.read(cx).workspace().clone());

            if let Some(workspace) = active_workspace {
                self.activate_thread_locally(&metadata, &workspace, false, window, cx);
            } else {
                let path_list = metadata.folder_paths().clone();
                if let Some((target_window, workspace)) =
                    self.find_open_workspace_for_thread(&metadata, cx)
                {
                    self.activate_thread_in_other_window(metadata, workspace, target_window, cx);
                } else {
                    let key = ProjectGroupKey::from_worktree_paths(
                        &metadata.worktree_paths,
                        metadata.remote_connection.clone(),
                    );
                    self.open_workspace_and_activate_thread(metadata, path_list, &key, window, cx);
                }
            }
            self.show_thread_list(window, cx);
            return;
        }

        let store = ThreadMetadataStore::global(cx);
        let task = if metadata.archived {
            store
                .read(cx)
                .get_archived_worktrees_for_thread(thread_id, cx)
        } else {
            Task::ready(Ok(Vec::new()))
        };
        let path_list = metadata.folder_paths().clone();

        let restore_task = cx.spawn_in(window, async move |this, cx| {
            let result: anyhow::Result<()> = async {
                let archived_worktrees = task.await?;

                if archived_worktrees.is_empty() {
                    this.update_in(cx, |this, window, cx| {
                        this.restoring_tasks.remove(&thread_id);
                        if metadata.archived {
                            ThreadMetadataStore::global(cx)
                                .update(cx, |store, cx| store.unarchive(thread_id, cx));
                        }

                        let current_workspace =
                            this.multi_workspace.upgrade().and_then(|multi_workspace| {
                                find_workspace_for_thread(multi_workspace.read(cx), &metadata, cx)
                            });

                        if let Some(workspace) = current_workspace {
                            this.activate_thread_locally(&metadata, &workspace, false, window, cx);
                        } else if let Some((target_window, workspace)) =
                            this.find_open_workspace_for_thread(&metadata, cx)
                        {
                            this.activate_thread_in_other_window(
                                metadata,
                                workspace,
                                target_window,
                                cx,
                            );
                        } else {
                            let key = ProjectGroupKey::from_worktree_paths(
                                &metadata.worktree_paths,
                                metadata.remote_connection.clone(),
                            );
                            this.open_workspace_and_activate_thread(
                                metadata, path_list, &key, window, cx,
                            );
                        }
                        this.show_thread_list(window, cx);
                    })?;
                    return anyhow::Ok(());
                }

                let mut path_replacements: Vec<(PathBuf, PathBuf)> = Vec::new();
                for row in &archived_worktrees {
                    match thread_worktree_archive::restore_worktree_via_git(
                        row,
                        metadata.remote_connection.as_ref(),
                        &mut *cx,
                    )
                    .await
                    {
                        Ok(restored_path) => {
                            thread_worktree_archive::cleanup_archived_worktree_record(
                                row,
                                metadata.remote_connection.as_ref(),
                                &mut *cx,
                            )
                            .await;
                            path_replacements.push((row.worktree_path.clone(), restored_path));
                        }
                        Err(error) => {
                            log::error!("Failed to restore worktree: {error:#}");
                            this.update_in(cx, |this, _window, cx| {
                                this.restoring_tasks.remove(&thread_id);
                                if let Some(weak_archive_view) = &weak_archive_view {
                                    weak_archive_view
                                        .update(cx, |view, cx| {
                                            view.clear_restoring(&thread_id, cx);
                                        })
                                        .ok();
                                }

                                if let Some(multi_workspace) = this.multi_workspace.upgrade() {
                                    let workspace = multi_workspace.read(cx).workspace().clone();
                                    workspace.update(cx, |workspace, cx| {
                                        struct RestoreWorktreeErrorToast;
                                        workspace.show_toast(
                                            Toast::new(
                                                NotificationId::unique::<RestoreWorktreeErrorToast>(
                                                ),
                                                format!("Failed to restore worktree: {error:#}"),
                                            )
                                            .autohide(),
                                            cx,
                                        );
                                    });
                                }
                            })
                            .ok();
                            return anyhow::Ok(());
                        }
                    }
                }

                if !path_replacements.is_empty() {
                    cx.update(|_window, cx| {
                        store.update(cx, |store, cx| {
                            store.update_restored_worktree_paths(thread_id, &path_replacements, cx);
                        });
                    })?;

                    let updated_metadata =
                        cx.update(|_window, cx| store.read(cx).entry(thread_id).cloned())?;

                    if let Some(updated_metadata) = updated_metadata {
                        let new_paths = updated_metadata.folder_paths().clone();
                        let key = ProjectGroupKey::from_worktree_paths(
                            &updated_metadata.worktree_paths,
                            updated_metadata.remote_connection.clone(),
                        );

                        cx.update(|_window, cx| {
                            store.update(cx, |store, cx| {
                                store.unarchive(updated_metadata.thread_id, cx);
                            });
                        })?;

                        this.update_in(cx, |this, window, cx| {
                            this.restoring_tasks.remove(&thread_id);
                            this.open_workspace_and_activate_thread(
                                updated_metadata,
                                new_paths,
                                &key,
                                window,
                                cx,
                            );
                            this.show_thread_list(window, cx);
                        })?;
                    }
                }

                anyhow::Ok(())
            }
            .await;
            if let Err(error) = result {
                log::error!("{error:#}");
            }
        });
        self.restoring_tasks.insert(thread_id, restore_task);
    }

    fn expand_selected_entry(
        &mut self,
        _: &SelectChild,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else { return };

        match self.contents.entries.get(ix) {
            Some(ListEntry::ProjectHeader { key, .. }) => {
                let key = key.clone();
                if self.is_group_collapsed(&key, cx) {
                    self.set_group_expanded(&key, true, cx);
                    self.update_entries(cx);
                } else if ix + 1 < self.contents.entries.len() {
                    self.selection = Some(ix + 1);
                    self.list_state.scroll_to_reveal_item(ix + 1);
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    fn collapse_selected_entry(
        &mut self,
        _: &SelectParent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else { return };

        match self.contents.entries.get(ix) {
            Some(ListEntry::ProjectHeader { key, .. }) => {
                let key = key.clone();
                if !self.is_group_collapsed(&key, cx) {
                    self.set_group_expanded(&key, false, cx);
                    self.update_entries(cx);
                }
            }
            Some(ListEntry::Thread(_) | ListEntry::Terminal(_)) => {
                for i in (0..ix).rev() {
                    if let Some(ListEntry::ProjectHeader { key, .. }) = self.contents.entries.get(i)
                    {
                        let key = key.clone();
                        self.selection = Some(i);
                        self.set_group_expanded(&key, false, cx);
                        self.update_entries(cx);
                        break;
                    }
                }
            }
            None => {}
        }
    }

    fn toggle_selected_fold(
        &mut self,
        _: &editor::actions::ToggleFold,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else { return };

        // Find the group header for the current selection.
        let header_ix = match self.contents.entries.get(ix) {
            Some(ListEntry::ProjectHeader { .. }) => Some(ix),
            Some(ListEntry::Thread(_) | ListEntry::Terminal(_)) => (0..ix).rev().find(|&i| {
                matches!(
                    self.contents.entries.get(i),
                    Some(ListEntry::ProjectHeader { .. })
                )
            }),
            None => None,
        };

        if let Some(header_ix) = header_ix {
            if let Some(ListEntry::ProjectHeader { key, .. }) = self.contents.entries.get(header_ix)
            {
                let key = key.clone();
                if self.is_group_collapsed(&key, cx) {
                    self.set_group_expanded(&key, true, cx);
                } else {
                    self.selection = Some(header_ix);
                    self.set_group_expanded(&key, false, cx);
                }
                self.update_entries(cx);
            }
        }
    }

    fn fold_all(
        &mut self,
        _: &editor::actions::FoldAll,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(mw) = self.multi_workspace.upgrade() {
            mw.update(cx, |mw, _cx| {
                mw.set_all_groups_expanded(false);
            });
        }
        self.update_entries(cx);
    }

    fn unfold_all(
        &mut self,
        _: &editor::actions::UnfoldAll,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(mw) = self.multi_workspace.upgrade() {
            mw.update(cx, |mw, _cx| {
                mw.set_all_groups_expanded(true);
            });
        }
        self.update_entries(cx);
    }

    fn stop_thread(&mut self, thread_id: &agent_ui::ThreadId, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();
        for workspace in workspaces {
            if let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                let cancelled =
                    agent_panel.update(cx, |panel, cx| panel.cancel_thread(thread_id, cx));
                if cancelled {
                    return;
                }
            }
        }
    }

    /// Find the entry to select after the entry at `current_position` is
    /// removed: the nearest activatable entry in the same project section,
    /// below first, then above. Only when that section has no other
    /// activatable entry, the nearest one in the whole list.
    fn neighboring_activatable_entry(&self, current_position: usize) -> Option<ActivatableEntry> {
        let entries = &self.contents.entries;
        let is_header = |entry: &ListEntry| matches!(entry, ListEntry::ProjectHeader { .. });

        let section_start = entries
            .get(..current_position)?
            .iter()
            .rposition(is_header)
            .map_or(0, |header| header + 1);
        let section_end = entries
            .get(current_position + 1..)?
            .iter()
            .position(is_header)
            .map_or(entries.len(), |offset| current_position + 1 + offset);

        for (start, end) in [(section_start, section_end), (0, entries.len())] {
            let Some(before) = entries.get(start..current_position) else {
                continue;
            };
            let Some(after) = entries.get(current_position + 1..end) else {
                continue;
            };

            let Some(entry) = after
                .iter()
                .chain(before.iter().rev())
                .find_map(ActivatableEntry::from_list_entry)
            else {
                continue;
            };
            return Some(entry);
        }
        None
    }

    fn activate_entry(
        &mut self,
        entry: &ActivatableEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match entry {
            ActivatableEntry::Thread { metadata, .. } => {
                let Some(workspace) = self.multi_workspace.upgrade().and_then(|multi_workspace| {
                    multi_workspace
                        .read(cx)
                        .workspace_for_paths(metadata.folder_paths(), None, cx)
                }) else {
                    return false;
                };

                self.active_entry = Some(ActiveEntry::Thread {
                    thread_id: metadata.thread_id,
                    session_id: metadata.session_id.clone(),
                    workspace: workspace.clone(),
                });
                self.activate_workspace(&workspace, window, cx);
                Self::load_agent_thread_in_workspace(&workspace, metadata, true, window, cx);
                true
            }
            ActivatableEntry::Terminal {
                metadata,
                workspace,
            } => {
                self.activate_terminal_entry(
                    metadata.clone(),
                    workspace.clone(),
                    false,
                    window,
                    cx,
                );
                true
            }
        }
    }

    fn activate_terminal_entry(
        &mut self,
        metadata: TerminalThreadMetadata,
        workspace: ThreadEntryWorkspace,
        retain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match workspace {
            ThreadEntryWorkspace::Open(workspace) => {
                self.activate_terminal_in_workspace(&workspace, metadata, retain, window, cx);
            }
            ThreadEntryWorkspace::Closed {
                folder_paths,
                project_group_key,
            } => {
                self.open_workspace_and_activate_terminal(
                    metadata,
                    folder_paths,
                    &project_group_key,
                    window,
                    cx,
                );
            }
        }
    }

    fn load_agent_terminal_in_workspace(
        workspace: &Entity<Workspace>,
        metadata: &TerminalThreadMetadata,
        focus: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let restore_terminal = |agent_panel: Entity<AgentPanel>,
                                metadata: &TerminalThreadMetadata,
                                focus: bool,
                                workspace: Option<&Workspace>,
                                window: &mut Window,
                                cx: &mut App| {
            agent_panel.update(cx, |panel, cx| {
                panel.restore_terminal(
                    metadata.clone(),
                    focus,
                    AgentThreadSource::Sidebar,
                    workspace,
                    window,
                    cx,
                );
            });
        };

        let mut existing_panel = None;
        workspace.update(cx, |workspace, cx| {
            if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                existing_panel = Some(panel);
            }
        });

        if let Some(agent_panel) = existing_panel {
            restore_terminal(agent_panel, metadata, focus, None, window, cx);
            workspace.update(cx, |workspace, cx| {
                if focus {
                    workspace.focus_panel::<AgentPanel>(window, cx);
                } else {
                    workspace.reveal_panel::<AgentPanel>(window, cx);
                }
            });
            return;
        }

        let workspace = workspace.downgrade();
        let metadata = metadata.clone();
        let mut async_window_cx = window.to_async(cx);
        cx.spawn(async move |_cx| {
            let panel = AgentPanel::load(workspace.clone(), async_window_cx.clone()).await?;

            workspace.update_in(&mut async_window_cx, |workspace, window, cx| {
                let panel = workspace.panel::<AgentPanel>(cx).unwrap_or_else(|| {
                    workspace.add_panel(panel.clone(), window, cx);
                    panel.clone()
                });
                restore_terminal(panel, &metadata, focus, Some(workspace), window, cx);
                if focus {
                    workspace.focus_panel::<AgentPanel>(window, cx);
                } else {
                    workspace.reveal_panel::<AgentPanel>(window, cx);
                }
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn activate_terminal_in_workspace(
        &mut self,
        workspace: &Entity<Workspace>,
        metadata: TerminalThreadMetadata,
        retain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let terminal_id = metadata.terminal_id;
        self.record_terminal_access(terminal_id);
        self.active_entry = Some(ActiveEntry::Terminal {
            terminal_id,
            workspace: workspace.clone(),
        });

        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.activate(workspace.clone(), None, window, cx);
            if retain {
                multi_workspace.retain_active_workspace(cx);
            }
        });

        Self::load_agent_terminal_in_workspace(workspace, &metadata, true, window, cx);

        self.update_entries(cx);
    }

    fn open_workspace_and_activate_terminal(
        &mut self,
        metadata: TerminalThreadMetadata,
        folder_paths: PathList,
        project_group_key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let host = project_group_key.host().cloned();
        let provisional_key = Some(project_group_key.clone());
        let active_workspace = multi_workspace.read(cx).workspace().clone();
        let modal_workspace = active_workspace.clone();

        let open_task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                folder_paths,
                host,
                provisional_key,
                |options, window, cx| connect_remote(active_workspace, options, window, cx),
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = open_task.await;
            remote_connection::dismiss_connection_modal(&modal_workspace, cx);
            let workspace = result?;
            this.update_in(cx, |this, window, cx| {
                this.activate_terminal_in_workspace(&workspace, metadata, false, window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn should_load_closed_workspace_for_archive(
        &self,
        folder_paths: &PathList,
        project_group_key: &ProjectGroupKey,
        remote_connection: Option<&RemoteConnectionOptions>,
        except_thread_id: Option<ThreadId>,
        except_terminal_id: Option<TerminalId>,
        cx: &App,
    ) -> bool {
        if folder_paths.is_empty() || folder_paths == project_group_key.path_list() {
            return false;
        }

        let archive_workspaces = self.archive_workspaces(cx);
        let thread_store = ThreadMetadataStore::global(cx);
        let thread_store = thread_store.read(cx);
        if folder_paths.ordered_paths().any(|path| {
            Self::path_is_referenced_by_unarchived_threads_for_archive(
                &thread_store,
                except_thread_id,
                path,
                remote_connection,
                &archive_workspaces,
                cx,
            )
        }) {
            return false;
        }

        TerminalThreadMetadataStore::try_global(cx).is_none_or(|terminal_store| {
            let terminal_store = terminal_store.read(cx);
            !folder_paths.ordered_paths().any(|path| {
                terminal_store.path_is_referenced_by_terminal(
                    except_terminal_id,
                    path,
                    remote_connection,
                )
            })
        })
    }

    fn path_is_referenced_by_unarchived_threads_for_archive(
        thread_store: &ThreadMetadataStore,
        except_thread_id: Option<ThreadId>,
        path: &Path,
        remote_connection: Option<&RemoteConnectionOptions>,
        archive_workspaces: &[Entity<Workspace>],
        cx: &App,
    ) -> bool {
        thread_store.path_is_referenced_by_unarchived_threads_matching(
            except_thread_id,
            path,
            remote_connection,
            |thread| Self::thread_blocks_worktree_archive(thread, archive_workspaces, cx),
        )
    }

    fn archive_workspaces(&self, cx: &App) -> Vec<Entity<Workspace>> {
        let multi_workspace = self.multi_workspace.upgrade();
        thread_worktree_archive::workspaces_for_archive(multi_workspace.as_ref(), cx)
    }

    fn count_threads_blocking_worktree_archive(
        &self,
        path_list: &PathList,
        remote_connection: Option<&RemoteConnectionOptions>,
        except_thread_id: Option<ThreadId>,
        cx: &App,
    ) -> usize {
        let archive_workspaces = self.archive_workspaces(cx);
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entries_for_path(path_list, remote_connection)
            .filter(|thread| Some(thread.thread_id) != except_thread_id)
            .filter(|thread| Self::thread_blocks_worktree_archive(thread, &archive_workspaces, cx))
            .count()
    }

    fn roots_to_archive_for_paths(
        &self,
        folder_paths: &PathList,
        remote_connection: Option<&RemoteConnectionOptions>,
        except_thread_id: Option<ThreadId>,
        except_terminal_id: Option<TerminalId>,
        cx: &App,
    ) -> Vec<thread_worktree_archive::RootPlan> {
        let workspaces = self.archive_workspaces(cx);
        folder_paths
            .ordered_paths()
            .filter_map(|path| {
                thread_worktree_archive::build_root_plan(path, remote_connection, &workspaces, cx)
            })
            .filter(|plan| {
                let store = ThreadMetadataStore::global(cx);
                let store = store.read(cx);
                !Self::path_is_referenced_by_unarchived_threads_for_archive(
                    &store,
                    except_thread_id,
                    plan.root_path.as_path(),
                    remote_connection,
                    &workspaces,
                    cx,
                )
            })
            .filter(|root| {
                TerminalThreadMetadataStore::try_global(cx).is_none_or(|terminal_store| {
                    !terminal_store.read(cx).path_is_referenced_by_terminal(
                        except_terminal_id,
                        root.root_path.as_path(),
                        remote_connection,
                    )
                })
            })
            .collect()
    }

    fn linked_worktree_workspace_to_remove(
        &self,
        folder_paths: &PathList,
        remote_connection: Option<&RemoteConnectionOptions>,
        except_thread_id: Option<ThreadId>,
        except_terminal_id: Option<TerminalId>,
        roots_to_archive: &[thread_worktree_archive::RootPlan],
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        if folder_paths.is_empty() {
            return None;
        }

        let remaining = self.count_threads_blocking_worktree_archive(
            folder_paths,
            remote_connection,
            except_thread_id,
            cx,
        );

        if remaining > 0 {
            return None;
        }

        let multi_workspace = self.multi_workspace.upgrade()?;
        let workspace =
            multi_workspace
                .read(cx)
                .workspace_for_paths(folder_paths, remote_connection, cx)?;

        if workspace_has_terminal_metadata_except(&workspace, except_terminal_id, cx) {
            return None;
        }

        if !roots_to_archive.is_empty() {
            let archive_paths: HashSet<&Path> = roots_to_archive
                .iter()
                .map(|root| root.root_path.as_path())
                .collect();
            let project = workspace.read(cx).project().clone();
            let visible_worktree_paths = project
                .read(cx)
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).abs_path())
                .collect::<Vec<_>>();
            return (!visible_worktree_paths.is_empty()
                && visible_worktree_paths
                    .iter()
                    .all(|path| archive_paths.contains(path.as_ref())))
            .then_some(workspace);
        }

        let group_key = workspace.read(cx).project_group_key(cx);
        (group_key.path_list() != folder_paths).then_some(workspace)
    }

    fn delete_empty_drafts_for_archive_roots(
        &self,
        roots: &[thread_worktree_archive::RootPlan],
        cx: &mut Context<Self>,
    ) {
        self.delete_empty_drafts_for_archive_targets(
            roots
                .iter()
                .map(|root| (root.root_path.as_path(), root.remote_connection.as_ref())),
            cx,
        );
    }

    fn delete_empty_drafts_for_archive_paths(
        &self,
        paths: &PathList,
        remote_connection: Option<&RemoteConnectionOptions>,
        cx: &mut Context<Self>,
    ) {
        self.delete_empty_drafts_for_archive_targets(
            paths
                .ordered_paths()
                .map(|path| (path.as_path(), remote_connection)),
            cx,
        );
    }

    fn delete_empty_drafts_for_archive_targets<'a>(
        &self,
        targets: impl IntoIterator<Item = (&'a Path, Option<&'a RemoteConnectionOptions>)>,
        cx: &mut Context<Self>,
    ) {
        let targets = targets.into_iter().collect::<Vec<_>>();
        if targets.is_empty() {
            return;
        }

        let archive_workspaces = self.archive_workspaces(cx);
        let draft_thread_ids = ThreadMetadataStore::global(cx)
            .read(cx)
            .unarchived_draft_ids_matching(|thread| {
                targets.iter().any(|(path, remote_connection)| {
                    thread.matches_remote_connection(*remote_connection)
                        && thread.references_folder_path(path)
                }) && !Self::thread_blocks_worktree_archive(thread, &archive_workspaces, cx)
            });
        if draft_thread_ids.is_empty() {
            return;
        }

        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.delete_all(draft_thread_ids, cx);
        });
    }

    fn thread_blocks_worktree_archive(
        thread: &ThreadMetadata,
        archive_workspaces: &[Entity<Workspace>],
        cx: &App,
    ) -> bool {
        if !thread.is_draft() {
            return true;
        }

        agent_ui::draft_prompt_store::draft_has_user_content(
            thread.thread_id,
            archive_workspaces,
            cx,
        )
    }

    async fn wait_for_archive_workspace_metadata(
        workspace: &Entity<Workspace>,
        cx: &mut gpui::AsyncApp,
    ) {
        let scans_complete =
            workspace.read_with(cx, |workspace, cx| workspace.worktree_scans_complete(cx));
        scans_complete.await;

        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        let barriers = project.update(cx, |project, cx| {
            let repositories = project
                .repositories(cx)
                .values()
                .cloned()
                .collect::<Vec<_>>();
            repositories
                .into_iter()
                .map(|repository| repository.update(cx, |repository, _| repository.barrier()))
                .collect::<Vec<_>>()
        });
        for barrier in barriers {
            let result: anyhow::Result<()> = barrier.await.map_err(|_| {
                anyhow::anyhow!("git repository barrier canceled while archiving worktree")
            });
            result.log_err();
        }
    }

    /// Closed linked-worktree entries need an open workspace so archive root
    /// planning can inspect repositories before deleting the worktree.
    fn open_workspace_for_archive(
        &mut self,
        folder_paths: PathList,
        project_group_key: ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Entity<Workspace>, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let host = project_group_key.host().cloned();
        let active_workspace = multi_workspace.read(cx).workspace().clone();
        let modal_workspace = active_workspace.clone();

        let open_task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                folder_paths,
                host,
                Some(project_group_key),
                |options, window, cx| connect_remote(active_workspace, options, window, cx),
                None,
                OpenMode::Add,
                None,
                window,
                cx,
            )
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = open_task.await;
            remote_connection::dismiss_connection_modal(&modal_workspace, cx);
            let workspace = result?;
            Self::wait_for_archive_workspace_metadata(&workspace, cx).await;

            this.update_in(cx, |this, window, cx| then(this, workspace, window, cx))?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn close_terminal(
        &mut self,
        metadata: &TerminalThreadMetadata,
        workspace: &ThreadEntryWorkspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let ThreadEntryWorkspace::Closed {
            folder_paths,
            project_group_key,
        } = workspace
            && self.should_load_closed_workspace_for_archive(
                folder_paths,
                project_group_key,
                metadata.remote_connection.as_ref(),
                None,
                Some(metadata.terminal_id),
                cx,
            )
        {
            let metadata = metadata.clone();
            self.open_workspace_for_archive(
                folder_paths.clone(),
                project_group_key.clone(),
                window,
                cx,
                move |this, workspace, window, cx| {
                    this.close_terminal(
                        &metadata,
                        &ThreadEntryWorkspace::Open(workspace),
                        window,
                        cx,
                    );
                },
            );
            return;
        }

        let terminal_id = metadata.terminal_id;
        let is_active = self
            .active_entry
            .as_ref()
            .is_some_and(|entry| entry.is_active_terminal(terminal_id));
        let neighbor = self
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    ListEntry::Terminal(terminal)
                        if terminal.metadata.terminal_id == terminal_id
                )
            })
            .and_then(|position| self.neighboring_activatable_entry(position));

        let terminal_folder_paths = metadata.folder_paths().clone();
        let roots_to_archive = self.roots_to_archive_for_paths(
            metadata.folder_paths(),
            metadata.remote_connection.as_ref(),
            None,
            Some(terminal_id),
            cx,
        );

        let workspace_to_remove = self.linked_worktree_workspace_to_remove(
            &terminal_folder_paths,
            metadata.remote_connection.as_ref(),
            None,
            Some(terminal_id),
            &roots_to_archive,
            cx,
        );

        let mut workspaces_to_remove: Vec<Entity<Workspace>> =
            workspace_to_remove.into_iter().collect();
        let close_item_tasks = self.close_items_for_archived_worktrees(
            &roots_to_archive,
            &mut workspaces_to_remove,
            window,
            cx,
        );

        let terminal_workspace_removed = matches!(
            workspace,
            ThreadEntryWorkspace::Open(workspace) if workspaces_to_remove.contains(workspace)
        );
        let metadata = metadata.clone();
        let workspace = workspace.clone();

        self.remove_workspaces_then(
            workspaces_to_remove,
            close_item_tasks,
            window,
            cx,
            move |this, window, cx| {
                if terminal_workspace_removed {
                    this.delete_empty_drafts_for_archive_paths(
                        metadata.folder_paths(),
                        metadata.remote_connection.as_ref(),
                        cx,
                    );
                }
                // If the terminal's workspace has already been removed, don't
                // synthesize a fallback draft in the detached AgentPanel.
                this.close_terminal_entry(
                    &metadata,
                    &workspace,
                    is_active,
                    neighbor.as_ref(),
                    !terminal_workspace_removed,
                    roots_to_archive,
                    window,
                    cx,
                );
            },
        );
    }

    fn close_terminal_entry(
        &mut self,
        metadata: &TerminalThreadMetadata,
        workspace: &ThreadEntryWorkspace,
        is_active: bool,
        neighbor: Option<&ActivatableEntry>,
        activate_panel_draft: bool,
        roots_to_archive: Vec<thread_worktree_archive::RootPlan>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let terminal_id = metadata.terminal_id;
        let defer_draft_activation = activate_panel_draft && is_active && neighbor.is_some();

        // Closing from the sidebar must not steal focus, since the row's
        // workspace may not be the active workspace.
        if let ThreadEntryWorkspace::Open(workspace) = workspace {
            workspace.update(cx, |workspace, cx| {
                if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                    panel.update(cx, |panel, cx| {
                        if defer_draft_activation || !activate_panel_draft {
                            panel.close_terminal_without_activating_draft(terminal_id, window, cx);
                        } else {
                            panel.close_terminal(terminal_id, window, cx);
                        }
                    });
                }
            });
        }
        if let Some(store) = TerminalThreadMetadataStore::try_global(cx) {
            store.update(cx, |store, cx| {
                store.delete(terminal_id, cx);
            });
        }

        self.start_detached_archive_worktree_task(roots_to_archive, cx);

        if is_active {
            self.active_entry = None;
            if neighbor
                .as_ref()
                .is_some_and(|neighbor| self.activate_entry(neighbor, window, cx))
            {
                return;
            }
            if defer_draft_activation && let ThreadEntryWorkspace::Open(workspace) = workspace {
                workspace.update(cx, |workspace, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
                        });
                    }
                });
            }
            self.sync_active_entry_from_active_workspace(cx);
        }
        self.update_entries(cx);
    }

    fn remove_workspaces_then(
        &mut self,
        workspaces_to_remove: Vec<Entity<Workspace>>,
        close_item_tasks: Vec<Task<anyhow::Result<()>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
        finish: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if workspaces_to_remove.is_empty() && close_item_tasks.is_empty() {
            finish(self, window, cx);
            return;
        }

        let remove_task = if workspaces_to_remove.is_empty() {
            None
        } else {
            let Some(multi_workspace) = self.multi_workspace.upgrade() else {
                return;
            };
            Some(multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.remove(workspaces_to_remove, RemovalIntent::KeepProject, window, cx)
            }))
        };

        cx.spawn_in(window, async move |this, cx| {
            if let Some(remove_task) = remove_task
                && !remove_task.await?
            {
                return anyhow::Ok(());
            }

            for task in close_item_tasks {
                let result: anyhow::Result<()> = task.await;
                result.log_err();
            }

            this.update_in(cx, |this, window, cx| finish(this, window, cx))?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn close_items_for_archived_worktrees(
        &self,
        roots_to_archive: &[thread_worktree_archive::RootPlan],
        workspaces_to_remove: &mut Vec<Entity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Task<anyhow::Result<()>>> {
        if roots_to_archive.is_empty() {
            return Vec::new();
        }

        let archive_paths: HashSet<&Path> = roots_to_archive
            .iter()
            .map(|root| root.root_path.as_path())
            .collect();

        let mut mixed_workspaces: Vec<(Entity<Workspace>, Vec<WorktreeId>)> = Vec::new();

        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            let all_workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();

            for workspace in all_workspaces {
                if workspaces_to_remove.contains(&workspace) {
                    continue;
                }

                let project = workspace.read(cx).project().read(cx);
                let visible_worktrees: Vec<_> = project
                    .visible_worktrees(cx)
                    .map(|worktree| (worktree.read(cx).id(), worktree.read(cx).abs_path()))
                    .collect();

                let archived_worktree_ids: Vec<WorktreeId> = visible_worktrees
                    .iter()
                    .filter(|(_, path)| archive_paths.contains(path.as_ref()))
                    .map(|(id, _)| *id)
                    .collect();

                if archived_worktree_ids.is_empty() {
                    continue;
                }

                if visible_worktrees.len() == archived_worktree_ids.len() {
                    workspaces_to_remove.push(workspace);
                } else {
                    mixed_workspaces.push((workspace, archived_worktree_ids));
                }
            }
        }

        let mut close_item_tasks = Vec::new();
        for (workspace, archived_worktree_ids) in &mixed_workspaces {
            let panes: Vec<_> = workspace.read(cx).panes().to_vec();
            for pane in panes {
                let items_to_close: Vec<EntityId> = pane
                    .read(cx)
                    .items()
                    .filter(|item| {
                        item.project_path(cx)
                            .is_some_and(|pp| archived_worktree_ids.contains(&pp.worktree_id))
                    })
                    .map(|item| item.item_id())
                    .collect();

                if !items_to_close.is_empty() {
                    let task = pane.update(cx, |pane, cx| {
                        pane.close_items(window, cx, SaveIntent::Close, &|item_id| {
                            items_to_close.contains(&item_id)
                        })
                    });
                    close_item_tasks.push(task);
                }
            }
        }

        close_item_tasks
    }

    fn archive_thread(
        &mut self,
        session_id: &acp::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (metadata, thread_entry) = self.thread_to_archive(session_id, cx);

        if let (
            Some(metadata),
            Some(ThreadEntryWorkspace::Closed {
                folder_paths,
                project_group_key,
            }),
        ) = (
            metadata.as_ref(),
            thread_entry.as_ref().map(|thread| &thread.workspace),
        ) && self.should_load_closed_workspace_for_archive(
            folder_paths,
            project_group_key,
            metadata.remote_connection.as_ref(),
            Some(metadata.thread_id),
            None,
            cx,
        ) {
            let session_id = session_id.clone();
            self.open_workspace_for_archive(
                folder_paths.clone(),
                project_group_key.clone(),
                window,
                cx,
                move |this, _workspace, window, cx| {
                    this.update_entries(cx);
                    let (metadata, thread_entry) = this.thread_to_archive(&session_id, cx);
                    this.archive_thread_in_loaded_workspace(
                        &session_id,
                        metadata,
                        thread_entry,
                        window,
                        cx,
                    );
                },
            );
            return;
        }

        self.archive_thread_in_loaded_workspace(session_id, metadata, thread_entry, window, cx);
    }

    fn thread_to_archive(
        &self,
        session_id: &acp::SessionId,
        cx: &App,
    ) -> (Option<ThreadMetadata>, Option<Arc<ThreadEntry>>) {
        let metadata = ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(session_id)
            .cloned();
        let metadata_thread_id = metadata.as_ref().map(|metadata| metadata.thread_id);
        let thread_entry = self.contents.entries.iter().find_map(|entry| match entry {
            ListEntry::Thread(thread) => metadata_thread_id
                .map_or_else(
                    || thread.metadata.session_id.as_ref() == Some(session_id),
                    |thread_id| thread.metadata.thread_id == thread_id,
                )
                .then(|| thread.clone()),
            _ => None,
        });
        (metadata, thread_entry)
    }

    fn archive_thread_in_loaded_workspace(
        &mut self,
        session_id: &acp::SessionId,
        metadata: Option<ThreadMetadata>,
        thread_entry: Option<Arc<ThreadEntry>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let metadata_thread_id = metadata.as_ref().map(|metadata| metadata.thread_id);
        let thread_id = metadata_thread_id.or_else(|| {
            thread_entry
                .as_ref()
                .map(|thread| thread.metadata.thread_id)
        });
        let active_workspace = thread_id.and_then(|thread_id| {
            self.active_entry.as_ref().and_then(|entry| {
                if entry.is_active_thread(&thread_id) {
                    Some(entry.workspace().clone())
                } else {
                    None
                }
            })
        });
        let thread_folder_paths = metadata
            .as_ref()
            .map(|metadata| metadata.folder_paths().clone())
            .or_else(|| {
                thread_entry
                    .as_ref()
                    .map(|thread| thread.metadata.folder_paths().clone())
            })
            .or_else(|| {
                active_workspace
                    .as_ref()
                    .map(|workspace| PathList::new(&workspace.read(cx).root_paths(cx)))
            });

        // Compute which linked worktree roots should be archived from disk if
        // this thread is archived. This must happen before we remove any
        // workspace from the MultiWorkspace, because `build_root_plan` needs
        // the currently open workspaces in order to find the affected projects
        // and repository handles for each linked worktree.
        let roots_to_archive = metadata
            .as_ref()
            .map(|metadata| {
                self.roots_to_archive_for_paths(
                    metadata.folder_paths(),
                    metadata.remote_connection.as_ref(),
                    thread_id,
                    None,
                    cx,
                )
            })
            .unwrap_or_default();

        let current_pos = self.contents.entries.iter().position(|entry| match entry {
            ListEntry::Thread(thread) => thread_id.map_or_else(
                || thread.metadata.session_id.as_ref() == Some(session_id),
                |tid| thread.metadata.thread_id == tid,
            ),
            _ => false,
        });
        let neighbor =
            current_pos.and_then(|position| self.neighboring_activatable_entry(position));

        // Check if archiving this thread would leave its worktree workspace
        // with no threads, requiring workspace removal.
        let workspace_to_remove = thread_folder_paths.as_ref().and_then(|folder_paths| {
            let thread_remote_connection =
                metadata.as_ref().and_then(|m| m.remote_connection.as_ref());
            self.linked_worktree_workspace_to_remove(
                folder_paths,
                thread_remote_connection,
                thread_id,
                None,
                &roots_to_archive,
                cx,
            )
        });

        // Also find workspaces for root plans that aren't covered by
        // workspace_to_remove. For workspaces that exclusively contain
        // worktrees being archived, remove the whole workspace. For
        // "mixed" workspaces (containing both archived and non-archived
        // worktrees), close only the editor items referencing the
        // archived worktrees so their Entity<Worktree> handles are
        // dropped without destroying the user's workspace layout.
        let mut workspaces_to_remove: Vec<Entity<Workspace>> =
            workspace_to_remove.into_iter().collect();
        let close_item_tasks = self.close_items_for_archived_worktrees(
            &roots_to_archive,
            &mut workspaces_to_remove,
            window,
            cx,
        );

        let removed_workspace = !workspaces_to_remove.is_empty();
        let session_id = session_id.clone();
        let thread_remote_connection = metadata
            .as_ref()
            .and_then(|metadata| metadata.remote_connection.clone());

        self.remove_workspaces_then(
            workspaces_to_remove,
            close_item_tasks,
            window,
            cx,
            move |this, window, cx| {
                if removed_workspace && let Some(thread_folder_paths) = thread_folder_paths.as_ref()
                {
                    this.delete_empty_drafts_for_archive_paths(
                        thread_folder_paths,
                        thread_remote_connection.as_ref(),
                        cx,
                    );
                }
                let in_flight = thread_id
                    .and_then(|tid| this.start_archive_worktree_task(tid, roots_to_archive, cx));
                this.archive_and_activate(
                    &session_id,
                    thread_id,
                    neighbor.as_ref(),
                    thread_folder_paths.as_ref(),
                    thread_remote_connection.as_ref(),
                    in_flight,
                    window,
                    cx,
                );
            },
        );
    }

    /// Archive a thread and activate the nearest neighbor or a draft.
    ///
    /// IMPORTANT: when activating a neighbor or creating a fallback draft,
    /// this method also activates the target workspace in the MultiWorkspace.
    /// This is critical because `rebuild_contents` derives the active
    /// workspace from `mw.workspace()`. If the linked worktree workspace is
    /// still active after archiving its last thread, `rebuild_contents` sees
    /// the threadless linked worktree as active and emits a spurious
    /// "+ New Thread" entry with the worktree chip — keeping the worktree
    /// alive and preventing disk cleanup.
    ///
    /// When `in_flight_archive` is present, it is the background task that
    /// persists the linked worktree's git state and deletes it from disk.
    /// We attach it to the metadata store at the same time we mark the thread
    /// archived so failures can automatically unarchive the thread and user-
    /// initiated unarchive can cancel the task.
    fn archive_and_activate(
        &mut self,
        _session_id: &acp::SessionId,
        thread_id: Option<agent_ui::ThreadId>,
        neighbor: Option<&ActivatableEntry>,
        thread_folder_paths: Option<&PathList>,
        thread_remote_connection: Option<&RemoteConnectionOptions>,
        in_flight_archive: Option<(Task<()>, async_channel::Sender<()>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread_id) = thread_id {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.archive(thread_id, in_flight_archive, cx);
            });
        }

        let is_active = self
            .active_entry
            .as_ref()
            .is_some_and(|entry| thread_id.is_some_and(|tid| entry.is_active_thread(&tid)));

        if is_active {
            self.active_entry = None;
        }

        if !is_active {
            // The user is looking at a different thread/draft. Clear the
            // archived thread from its workspace's panel so that switching
            // to that workspace later doesn't show a stale thread.
            if let Some(folder_paths) = thread_folder_paths {
                if let Some(workspace) = self.multi_workspace.upgrade().and_then(|mw| {
                    mw.read(cx)
                        .workspace_for_paths(folder_paths, thread_remote_connection, cx)
                }) {
                    if let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                        let panel_shows_archived = panel
                            .read(cx)
                            .active_conversation_view()
                            .map(|cv| cv.read(cx).parent_id())
                            .is_some_and(|live_thread_id| {
                                thread_id.is_some_and(|id| id == live_thread_id)
                            });
                        if panel_shows_archived {
                            panel.update(cx, |panel, cx| {
                                panel.clear_base_view(window, cx);
                            });
                        }
                    }
                }
            }
            return;
        }

        if neighbor.is_some_and(|neighbor| self.activate_entry(neighbor, window, cx)) {
            return;
        }

        // No neighbor or its workspace isn't open — just clear the
        // panel so the group is left empty.
        if let Some(folder_paths) = thread_folder_paths {
            let workspace = self.multi_workspace.upgrade().and_then(|mw| {
                mw.read(cx)
                    .workspace_for_paths(folder_paths, thread_remote_connection, cx)
            });
            if let Some(workspace) = workspace {
                if let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                    panel.update(cx, |panel, cx| {
                        panel.clear_base_view(window, cx);
                    });
                }
            }
        }
    }

    fn start_archive_worktree_task(
        &self,
        thread_id: ThreadId,
        roots: Vec<thread_worktree_archive::RootPlan>,
        cx: &mut Context<Self>,
    ) -> Option<(Task<()>, async_channel::Sender<()>)> {
        if roots.is_empty() {
            return None;
        }

        self.delete_empty_drafts_for_archive_roots(&roots, cx);

        let (cancel_tx, cancel_rx) = async_channel::bounded::<()>(1);
        let task = cx.spawn(async move |_this, cx| {
            match Self::archive_worktree_roots(roots, cancel_rx, cx).await {
                Ok(ArchiveWorktreeOutcome::Success) => {
                    cx.update(|cx| {
                        ThreadMetadataStore::global(cx).update(cx, |store, _cx| {
                            store.cleanup_completed_archive(thread_id);
                        });
                    });
                }
                Ok(ArchiveWorktreeOutcome::Cancelled) => {}
                Err(error) => {
                    log::error!("Failed to archive worktree: {error:#}");
                    cx.update(|cx| {
                        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                            store.unarchive(thread_id, cx);
                        });
                    });
                }
            }
        });

        Some((task, cancel_tx))
    }

    fn start_detached_archive_worktree_task(
        &self,
        roots: Vec<thread_worktree_archive::RootPlan>,
        cx: &mut Context<Self>,
    ) {
        if roots.is_empty() {
            return;
        }

        self.delete_empty_drafts_for_archive_roots(&roots, cx);

        let (cancel_tx, cancel_rx) = async_channel::bounded::<()>(1);
        cx.spawn(async move |_this, cx| {
            let outcome = Self::archive_worktree_roots(roots, cancel_rx, cx).await;
            drop(cancel_tx);
            match outcome {
                Ok(ArchiveWorktreeOutcome::Success | ArchiveWorktreeOutcome::Cancelled) => {}
                Err(error) => {
                    log::error!("Failed to archive worktree after closing sidebar item: {error:#}");
                }
            }
        })
        .detach();
    }

    async fn archive_worktree_roots(
        roots: Vec<thread_worktree_archive::RootPlan>,
        cancel_rx: async_channel::Receiver<()>,
        cx: &mut gpui::AsyncApp,
    ) -> anyhow::Result<ArchiveWorktreeOutcome> {
        let mut completed_persists: Vec<(i64, thread_worktree_archive::RootPlan)> = Vec::new();

        for root in &roots {
            if cancel_rx.is_closed() {
                for &(id, ref completed_root) in completed_persists.iter().rev() {
                    thread_worktree_archive::rollback_persist(id, completed_root, cx).await;
                }
                return Ok(ArchiveWorktreeOutcome::Cancelled);
            }

            match thread_worktree_archive::persist_worktree_state(root, cx).await {
                Ok(id) => {
                    completed_persists.push((id, root.clone()));
                }
                Err(error) => {
                    for &(id, ref completed_root) in completed_persists.iter().rev() {
                        thread_worktree_archive::rollback_persist(id, completed_root, cx).await;
                    }
                    return Err(error);
                }
            }

            if cancel_rx.is_closed() {
                for &(id, ref completed_root) in completed_persists.iter().rev() {
                    thread_worktree_archive::rollback_persist(id, completed_root, cx).await;
                }
                return Ok(ArchiveWorktreeOutcome::Cancelled);
            }

            if let Err(error) = thread_worktree_archive::remove_root(root.clone(), cx).await {
                if let Some(&(id, ref completed_root)) = completed_persists.last() {
                    if completed_root.root_path == root.root_path {
                        thread_worktree_archive::rollback_persist(id, completed_root, cx).await;
                        completed_persists.pop();
                    }
                }
                for &(id, ref completed_root) in completed_persists.iter().rev() {
                    thread_worktree_archive::rollback_persist(id, completed_root, cx).await;
                }
                return Err(error);
            }
        }

        Ok(ArchiveWorktreeOutcome::Success)
    }

    fn activate_workspace(
        &self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            multi_workspace.update(cx, |mw, cx| {
                mw.activate(workspace.clone(), None, window, cx);
            });
        }
    }

    fn archive_selected_thread(
        &mut self,
        _: &ArchiveSelectedThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else {
            return;
        };
        match self.contents.entries.get(ix) {
            Some(ListEntry::Thread(thread)) => {
                match thread.status {
                    AgentThreadStatus::Running
                    | AgentThreadStatus::WaitingForConfirmation
                    | AgentThreadStatus::Unconfirmed => {
                        return;
                    }
                    AgentThreadStatus::Completed | AgentThreadStatus::Error => {}
                }
                if thread.draft.is_some() {
                    let workspace = thread.workspace.clone();
                    let draft_id = thread.metadata.thread_id;
                    self.remove_draft(draft_id, &workspace, window, cx);
                } else if let Some(session_id) = thread.metadata.session_id.clone() {
                    self.archive_thread(&session_id, window, cx);
                }
            }
            Some(ListEntry::Terminal(terminal)) => {
                let metadata = terminal.metadata.clone();
                let workspace = terminal.workspace.clone();
                self.close_terminal(&metadata, &workspace, window, cx);
            }
            _ => {}
        }
    }

    fn rename_selected_thread(
        &mut self,
        _: &RenameSelectedThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else {
            return;
        };
        let Some((target, title)) = self
            .contents
            .entries
            .get(ix)
            .and_then(RenameTarget::from_entry)
        else {
            return;
        };
        self.start_renaming_entry(ix, target, title, window, cx);
    }

    fn record_thread_access(&mut self, id: &ThreadId) {
        self.thread_last_accessed.insert(*id, Utc::now());
    }

    fn record_terminal_access(&mut self, id: TerminalId) {
        self.terminal_last_accessed.insert(id, Utc::now());
    }

    fn record_thread_interacted(&mut self, thread_id: &agent_ui::ThreadId, cx: &mut App) {
        let store = ThreadMetadataStore::global(cx);
        store.update(cx, |store, cx| {
            store.update_interacted_at(thread_id, Utc::now(), cx);
        })
    }

    fn thread_display_time(metadata: &ThreadMetadata) -> DateTime<Utc> {
        metadata.interacted_at.unwrap_or(metadata.updated_at)
    }

    fn push_entries_by_display_time(
        entries: &mut Vec<ListEntry>,
        terminals: Vec<TerminalEntry>,
        threads: Vec<Arc<ThreadEntry>>,
        current_session_ids: &mut HashSet<acp::SessionId>,
        current_thread_ids: &mut HashSet<agent_ui::ThreadId>,
    ) {
        fn display_time(entry: &ListEntry) -> DateTime<Utc> {
            match entry {
                ListEntry::Thread(thread) if thread.draft == Some(DraftKind::Empty) => {
                    DateTime::<Utc>::MAX_UTC
                }
                ListEntry::Thread(thread) => Sidebar::thread_display_time(&thread.metadata),
                ListEntry::Terminal(terminal) => terminal.metadata.created_at,
                ListEntry::ProjectHeader { .. } => unreachable!(),
            }
        }

        let row_entries = terminals
            .into_iter()
            .map(ListEntry::Terminal)
            .chain(threads.into_iter().map(ListEntry::Thread))
            .sorted_by_key(|right| std::cmp::Reverse(display_time(right)));

        for entry in row_entries {
            if let ListEntry::Thread(thread) = &entry {
                if let Some(session_id) = &thread.metadata.session_id {
                    current_session_ids.insert(session_id.clone());
                }
                current_thread_ids.insert(thread.metadata.thread_id);
            }
            entries.push(entry);
        }
    }

    /// The sort order used by the ctrl-tab switcher
    fn switcher_entry_cmp(
        &self,
        left: &ThreadSwitcherEntry,
        right: &ThreadSwitcherEntry,
    ) -> Ordering {
        let sort_time = |entry: &ThreadSwitcherEntry| match entry {
            ThreadSwitcherEntry::Thread(entry) => self
                .thread_last_accessed
                .get(&entry.metadata.thread_id)
                .copied()
                .or(entry.metadata.interacted_at)
                .unwrap_or(entry.metadata.updated_at),
            ThreadSwitcherEntry::Terminal(entry) => self
                .terminal_last_accessed
                .get(&entry.metadata.terminal_id)
                .copied()
                .unwrap_or(entry.metadata.created_at),
        };

        // .reverse() = most recent first
        sort_time(left).cmp(&sort_time(right)).reverse()
    }

    fn mru_entries_for_switcher(&self, cx: &App) -> Vec<ThreadSwitcherEntry> {
        let mut current_header_label: Option<SharedString> = None;
        let mut current_header_key: Option<ProjectGroupKey> = None;
        let mut entries: Vec<ThreadSwitcherEntry> = self
            .contents
            .entries
            .iter()
            .filter_map(|entry| match entry {
                ListEntry::ProjectHeader { label, key, .. } => {
                    current_header_label = Some(label.clone());
                    current_header_key = Some(key.clone());
                    None
                }
                ListEntry::Thread(thread) => {
                    if thread.draft == Some(DraftKind::Empty) {
                        return None;
                    }
                    if let ThreadEntryWorkspace::Closed { .. } = &thread.workspace {
                        let key = current_header_key.as_ref()?;
                        let multi_workspace = self.multi_workspace.upgrade()?;
                        multi_workspace
                            .read(cx)
                            .workspaces_for_project_group(key, cx)
                            .next()?;
                    }
                    let workspace = thread.workspace.clone();
                    let notified = self.contents.is_thread_notified(&thread.metadata.thread_id);
                    let timestamp: SharedString =
                        format_history_entry_timestamp(Self::thread_display_time(&thread.metadata))
                            .into();
                    Some(ThreadSwitcherEntry::Thread(ThreadSwitcherThreadEntry {
                        title: thread.metadata.display_title(),
                        icon: thread.icon,
                        icon_from_external_svg: thread.icon_from_external_svg.clone(),
                        status: thread.status,
                        metadata: thread.metadata.clone(),
                        workspace,
                        project_name: current_header_label.clone(),
                        worktrees: thread
                            .worktrees
                            .iter()
                            .cloned()
                            .map(|mut wt| {
                                wt.highlight_positions = Vec::new();
                                wt
                            })
                            .collect(),
                        diff_stats: thread.diff_stats,
                        is_draft: thread.draft.is_some(),
                        is_title_generating: thread.is_title_generating,
                        notified,
                        timestamp,
                    }))
                }
                ListEntry::Terminal(terminal) => {
                    let timestamp: SharedString =
                        format_history_entry_timestamp(terminal.metadata.created_at).into();
                    Some(ThreadSwitcherEntry::Terminal(ThreadSwitcherTerminalEntry {
                        metadata: terminal.metadata.clone(),
                        workspace: terminal.workspace.clone(),
                        project_name: current_header_label.clone(),
                        worktrees: terminal
                            .worktrees
                            .iter()
                            .cloned()
                            .map(|mut wt| {
                                wt.highlight_positions = Vec::new();
                                wt
                            })
                            .collect(),
                        notified: self
                            .contents
                            .is_terminal_notified(terminal.metadata.terminal_id),
                        timestamp,
                    }))
                }
            })
            .collect();

        entries.sort_by(|a, b| self.switcher_entry_cmp(a, b));

        entries
    }

    fn dismiss_thread_switcher(&mut self, cx: &mut Context<Self>) {
        self.thread_switcher = None;
        self._thread_switcher_subscriptions.clear();
        if let Some(mw) = self.multi_workspace.upgrade() {
            mw.update(cx, |mw, cx| {
                mw.set_sidebar_overlay(None, cx);
            });
        }
    }

    fn on_toggle_thread_switcher(
        &mut self,
        action: &ToggleThreadSwitcher,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_thread_switcher_impl(action.select_last, window, cx);
    }

    fn preview_switcher_selection(
        &mut self,
        selection: &ThreadSwitcherSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match selection {
            ThreadSwitcherSelection::Thread {
                metadata,
                workspace,
            } => {
                if let ThreadEntryWorkspace::Open(workspace) = workspace {
                    if let Some(multi_workspace) = self.multi_workspace.upgrade() {
                        multi_workspace.update(cx, |multi_workspace, cx| {
                            multi_workspace.activate(workspace.clone(), None, window, cx);
                        });
                    }
                    self.active_entry = Some(ActiveEntry::Thread {
                        thread_id: metadata.thread_id,
                        session_id: metadata.session_id.clone(),
                        workspace: workspace.clone(),
                    });
                    self.update_entries(cx);
                    Self::load_agent_thread_in_workspace(workspace, metadata, false, window, cx);
                }
            }
            ThreadSwitcherSelection::Terminal {
                metadata,
                workspace,
            } => {
                if let ThreadEntryWorkspace::Open(workspace) = workspace {
                    if let Some(multi_workspace) = self.multi_workspace.upgrade() {
                        multi_workspace.update(cx, |multi_workspace, cx| {
                            multi_workspace.activate(workspace.clone(), None, window, cx);
                        });
                    }
                    self.active_entry = Some(ActiveEntry::Terminal {
                        terminal_id: metadata.terminal_id,
                        workspace: workspace.clone(),
                    });
                    self.update_entries(cx);
                    Self::load_agent_terminal_in_workspace(workspace, metadata, false, window, cx);
                }
            }
        }
    }

    fn confirm_switcher_selection(
        &mut self,
        selection: &ThreadSwitcherSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match selection {
            ThreadSwitcherSelection::Thread {
                metadata,
                workspace: ThreadEntryWorkspace::Open(workspace),
            } => {
                if let Some(multi_workspace) = self.multi_workspace.upgrade() {
                    multi_workspace.update(cx, |multi_workspace, cx| {
                        multi_workspace.activate(workspace.clone(), None, window, cx);
                        multi_workspace.retain_active_workspace(cx);
                    });
                }
                self.record_thread_access(&metadata.thread_id);
                self.active_entry = Some(ActiveEntry::Thread {
                    thread_id: metadata.thread_id,
                    session_id: metadata.session_id.clone(),
                    workspace: workspace.clone(),
                });
                self.update_entries(cx);
                self.dismiss_thread_switcher(cx);
                Self::load_agent_thread_in_workspace(workspace, metadata, true, window, cx);
            }
            ThreadSwitcherSelection::Thread {
                metadata,
                workspace:
                    ThreadEntryWorkspace::Closed {
                        folder_paths,
                        project_group_key,
                    },
            } => {
                self.record_thread_access(&metadata.thread_id);
                self.dismiss_thread_switcher(cx);
                self.open_workspace_and_activate_thread(
                    metadata.clone(),
                    folder_paths.clone(),
                    project_group_key,
                    window,
                    cx,
                );
            }
            ThreadSwitcherSelection::Terminal {
                metadata,
                workspace,
            } => {
                self.dismiss_thread_switcher(cx);
                self.activate_terminal_entry(metadata.clone(), workspace.clone(), true, window, cx);
            }
        }
    }

    fn toggle_thread_switcher_impl(
        &mut self,
        select_last: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread_switcher) = &self.thread_switcher {
            thread_switcher.update(cx, |switcher, cx| {
                if select_last {
                    switcher.select_previous(&SelectPrevious, window, cx);
                } else {
                    switcher.select_next(&SelectNext, window, cx);
                }
            });
            return;
        }

        let entries = self.mru_entries_for_switcher(cx);
        if entries.len() < 2 {
            return;
        }

        let weak_multi_workspace = self.multi_workspace.clone();

        // Snapshot the active entry (thread or terminal) so dismissal can
        // restore it.
        let original_active_entry = self.active_entry.clone();
        let original_metadata = match &original_active_entry {
            Some(ActiveEntry::Thread { thread_id, .. }) => {
                entries.iter().find_map(|entry| match entry {
                    ThreadSwitcherEntry::Thread(entry)
                        if *thread_id == entry.metadata.thread_id =>
                    {
                        Some(entry.metadata.clone())
                    }
                    _ => None,
                })
            }
            _ => None,
        };
        let original_workspace = self
            .multi_workspace
            .upgrade()
            .map(|mw| mw.read(cx).workspace().clone());

        let thread_switcher = cx.new(|cx| ThreadSwitcher::new(entries, select_last, window, cx));

        let mut subscriptions = Vec::new();

        subscriptions.push(cx.subscribe_in(&thread_switcher, window, {
            let thread_switcher = thread_switcher.clone();
            move |this, _emitter, event: &ThreadSwitcherEvent, window, cx| match event {
                ThreadSwitcherEvent::Preview(selection) => {
                    this.preview_switcher_selection(selection, window, cx);
                    let focus = thread_switcher.focus_handle(cx);
                    window.focus(&focus, cx);
                }
                ThreadSwitcherEvent::Confirmed(selection) => {
                    this.confirm_switcher_selection(selection, window, cx);
                }
                ThreadSwitcherEvent::Dismissed => {
                    if let Some(mw) = weak_multi_workspace.upgrade() {
                        if let Some(original_ws) = &original_workspace {
                            mw.update(cx, |mw, cx| {
                                mw.activate(original_ws.clone(), None, window, cx);
                            });
                        }
                    }
                    match &original_active_entry {
                        Some(ActiveEntry::Thread { .. }) => {
                            if let (Some(metadata), Some(original_ws)) =
                                (&original_metadata, &original_workspace)
                            {
                                this.active_entry = Some(ActiveEntry::Thread {
                                    thread_id: metadata.thread_id,
                                    session_id: metadata.session_id.clone(),
                                    workspace: original_ws.clone(),
                                });
                                this.update_entries(cx);
                                Self::load_agent_thread_in_workspace(
                                    original_ws,
                                    metadata,
                                    false,
                                    window,
                                    cx,
                                );
                            }
                        }
                        Some(ActiveEntry::Terminal {
                            terminal_id,
                            workspace,
                        }) => {
                            let terminal_id = *terminal_id;
                            let workspace = workspace.clone();
                            this.active_entry = Some(ActiveEntry::Terminal {
                                terminal_id,
                                workspace: workspace.clone(),
                            });
                            this.update_entries(cx);
                            workspace.update(cx, |workspace, cx| {
                                if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                                    panel.update(cx, |panel, cx| {
                                        panel.activate_terminal(terminal_id, false, window, cx);
                                    });
                                }
                            });
                        }
                        None => {}
                    }
                    this.dismiss_thread_switcher(cx);
                }
            }
        }));

        subscriptions.push(cx.subscribe_in(
            &thread_switcher,
            window,
            |this, _emitter, _event: &gpui::DismissEvent, _window, cx| {
                this.dismiss_thread_switcher(cx);
            },
        ));

        let focus = thread_switcher.focus_handle(cx);
        let overlay_view = gpui::AnyView::from(thread_switcher.clone());

        // Replay the initial preview that was emitted during construction
        // before subscriptions were wired up.
        let initial_preview = thread_switcher
            .read(cx)
            .selected_entry()
            .map(ThreadSwitcherEntry::selection);

        self.thread_switcher = Some(thread_switcher);
        self._thread_switcher_subscriptions = subscriptions;
        if let Some(mw) = self.multi_workspace.upgrade() {
            mw.update(cx, |mw, cx| {
                mw.set_sidebar_overlay(Some(overlay_view), cx);
            });
        }

        if let Some(selection) = initial_preview {
            self.preview_switcher_selection(&selection, window, cx);
        }

        window.focus(&focus, cx);
    }

    fn render_rename_title_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .h_full()
            .min_w_0()
            .flex_1()
            .capture_action(
                cx.listener(|this, _: &editor::actions::Newline, window, cx| {
                    this.finish_entry_rename(window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &Confirm, window, cx| {
                this.finish_entry_rename(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &editor::actions::Cancel, window, cx| {
                    this.finish_entry_rename(window, cx);
                }),
            )
            .child(self.rename_editor.clone())
            .into_any_element()
    }

    fn render_thread(
        &self,
        ix: usize,
        thread: &ThreadEntry,
        is_active: bool,
        is_focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let has_notification = self.contents.is_thread_notified(&thread.metadata.thread_id);

        let title: SharedString = thread.metadata.display_title();
        let metadata = thread.metadata.clone();
        let thread_workspace = thread.workspace.clone();

        let is_hovered = self.hovered_thread_index == Some(ix);
        let is_selected = is_active;
        let is_draft = thread.draft.is_some();
        let is_empty_draft = thread.draft == Some(DraftKind::Empty);
        let can_request_stop = matches!(
            thread.status,
            AgentThreadStatus::Running
                | AgentThreadStatus::WaitingForConfirmation
                | AgentThreadStatus::Unconfirmed
        );
        let is_renaming =
            self.rename_target == Some(RenameTarget::Thread(thread.metadata.thread_id));

        let thread_id_for_actions = thread.metadata.thread_id;
        let session_id_for_delete = thread.metadata.session_id.clone();
        let focus_handle = self.focus_handle.clone();
        let rename_title_editor = is_renaming.then(|| self.render_rename_title_editor(cx));

        let id = SharedString::from(format!("thread-entry-{}", ix));

        let sidebar_bg = if is_selected {
            sidebar_row_selected_background(cx)
        } else {
            sidebar_row_background(cx)
        };
        let color = cx.theme().colors();
        let button_hover_bg = color.element_background;
        let button_active_bg = color.element_active;

        let timestamp: SharedString = if is_empty_draft {
            SharedString::default()
        } else {
            format_history_entry_timestamp(Self::thread_display_time(&thread.metadata)).into()
        };

        let worktrees = apply_worktree_label_mode(
            thread.worktrees.clone(),
            cx.flag_value::<AgentThreadWorktreeLabelFlag>(),
        );

        let (icon, icon_svg) = if is_draft {
            (IconName::Circle, None)
        } else {
            (thread.icon, thread.icon_from_external_svg.clone())
        };

        let title_generating = thread.is_title_generating
            || self
                .regenerating_titles
                .contains(&thread.metadata.thread_id);

        // Filtered by one agent, the label would repeat what the filter says.
        let agent_label = self
            .agent_filter
            .is_none()
            .then(|| thread.metadata.task_agent.clone())
            .flatten()
            .map(|command| SharedString::from(format!("/{command}")));
        let thread_context = notes::NotesStore::try_global(cx).and_then(|store| {
            store
                .read(cx)
                .note_for_thread(&thread.metadata.thread_id.to_key_string())
                .map(|note| SharedString::from(notes::context_line(&note.body)))
        });
        let thread_item = ThreadItem::new(id, title.clone())
            .base_bg(sidebar_bg)
            .when_some(thread_context, |this, context| this.context(context))
            .icon(icon)
            .when_some(agent_label, |this, label| this.agent_label(label))
            .when(is_draft, |this| {
                this.icon_color(Color::Custom(cx.theme().colors().icon_muted.opacity(0.2)))
            })
            .when(is_selected && !is_draft, |this| {
                this.icon_color(Color::Accent)
            })
            .status(thread.status)
            .when_some(icon_svg, |this, svg| {
                this.custom_icon_from_external_svg(svg)
            })
            .worktrees(worktrees)
            .timestamp(timestamp)
            .highlight_positions(thread.highlight_positions.to_vec())
            .title_generating(title_generating)
            .notified(has_notification)
            .when(thread.diff_stats.lines_added > 0, |this| {
                this.added(thread.diff_stats.lines_added as usize)
            })
            .when(thread.diff_stats.lines_removed > 0, |this| {
                this.removed(thread.diff_stats.lines_removed as usize)
            })
            .hovered(is_hovered)
            .on_hover(cx.listener(move |this, is_hovered: &bool, _window, cx| {
                if *is_hovered {
                    this.hovered_thread_index = Some(ix);
                } else if this.hovered_thread_index == Some(ix) {
                    this.hovered_thread_index = None;
                }
                cx.notify();
            }))
            .when_some(rename_title_editor, |this, title_editor| {
                this.is_truncated(false).title_slot(title_editor)
            })
            .when(is_hovered && !is_renaming, |this| {
                let rename_button = IconButton::new(("rename-thread", ix), IconName::Pencil)
                    .hover_background(button_hover_bg)
                    .active_background(button_active_bg)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text(t!("sidebar.thread.edit")))
                    .on_click({
                        let title = title.clone();
                        let metadata = metadata.clone();
                        cx.listener(move |this, _, window, cx| {
                            this.open_thread_context_editor(&metadata, title.clone(), window, cx);
                        })
                    });

                let contextual_action: Option<AnyElement> = if can_request_stop {
                    Some(
                        IconButton::new("stop-thread", IconName::Stop)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Error)
                            .style(ButtonStyle::Tinted(TintColor::Error))
                            .tooltip(Tooltip::text(
                                if thread.status == AgentThreadStatus::Unconfirmed {
                                    "Request Stop (Activity Unconfirmed)"
                                } else {
                                    "Stop Generation"
                                },
                            ))
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                this.stop_thread(&thread_id_for_actions, cx);
                            }))
                            .into_any_element(),
                    )
                } else {
                    match thread.draft {
                        Some(DraftKind::Empty) => None,
                        Some(DraftKind::WithContent) => Some(
                            IconButton::new("discard_thread", IconName::Close)
                                .hover_background(button_hover_bg)
                                .active_background(button_active_bg)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Discard Draft"))
                                .on_click({
                                    let thread_workspace = thread_workspace.clone();
                                    cx.listener(move |this, _, window, cx| {
                                        this.remove_draft(
                                            thread_id_for_actions,
                                            &thread_workspace,
                                            window,
                                            cx,
                                        );
                                    })
                                })
                                .into_any_element(),
                        ),
                        None => Some(
                            IconButton::new("archive-thread", IconName::Archive)
                                .hover_background(button_hover_bg)
                                .active_background(button_active_bg)
                                .icon_size(IconSize::Small)
                                .tooltip({
                                    let focus_handle = focus_handle.clone();
                                    move |_window, cx| {
                                        Tooltip::for_action_in(
                                            "Archive Thread",
                                            &ArchiveSelectedThread,
                                            &focus_handle,
                                            cx,
                                        )
                                    }
                                })
                                .on_click({
                                    let session_id = session_id_for_delete.clone();
                                    cx.listener(move |this, _, window, cx| {
                                        if let Some(ref session_id) = session_id {
                                            this.archive_thread(session_id, window, cx);
                                        }
                                    })
                                })
                                .into_any_element(),
                        ),
                    }
                };

                this.action_slot(
                    h_flex()
                        .gap_0p5()
                        .child(rename_button)
                        .when_some(contextual_action, |this, action| this.child(action)),
                )
            })
            .on_click({
                let thread_workspace = thread_workspace.clone();
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    this.selection = None;
                    match &thread_workspace {
                        ThreadEntryWorkspace::Open(workspace) => {
                            let already_active = workspace
                                .read(cx)
                                .panel::<AgentPanel>(cx)
                                .is_some_and(|panel| {
                                    panel.read(cx).active_thread_id(cx) == Some(metadata.thread_id)
                                });
                            if event.modifiers().platform && !already_active {
                                Self::prepare_new_agent_tab(workspace, cx);
                            }
                            this.activate_thread(metadata.clone(), workspace, false, window, cx);
                        }
                        ThreadEntryWorkspace::Closed {
                            folder_paths,
                            project_group_key,
                        } => {
                            this.open_workspace_and_activate_thread(
                                metadata.clone(),
                                folder_paths.clone(),
                                project_group_key,
                                window,
                                cx,
                            );
                        }
                    }
                })
            });

        if is_draft || thread.metadata.session_id.is_none() {
            return sidebar_row_frame(thread_item.into_any_element(), is_selected, is_focused, cx);
        }

        let Some(session_id) = thread.metadata.session_id.clone() else {
            return sidebar_row_frame(thread_item.into_any_element(), is_selected, is_focused, cx);
        };

        let context_menu_id = SharedString::from(format!("thread-context-menu-{}", ix));
        let sidebar = cx.weak_entity();

        let active_workspace = self.active_workspace(cx);
        let thread_workspace = match &thread_workspace {
            ThreadEntryWorkspace::Open(workspace) => Some(workspace.clone()),
            ThreadEntryWorkspace::Closed { .. } => None,
        };

        let is_zed_thread = thread.metadata.agent_id.as_ref() == ZED_AGENT_ID.as_ref();
        let can_open_as_markdown = thread.is_live || is_zed_thread;
        let folder_paths = thread.metadata.folder_paths().clone();

        let thread_row = right_click_menu(context_menu_id)
            .trigger(move |_, _, _| thread_item)
            .menu({
                let thread_id = thread.metadata.thread_id;
                let markdown_title = Some(thread.metadata.display_title());
                let rename_title = title;
                move |_window, cx| {
                    let session_id = session_id.clone();
                    let sidebar = sidebar.clone();
                    let active_workspace = active_workspace.clone();
                    let thread_workspace = thread_workspace.clone();
                    let markdown_title = markdown_title.clone();
                    let rename_title = rename_title.clone();
                    let folder_paths = folder_paths.clone();
                    ContextMenu::build(_window, cx, move |mut menu, _window, _cx| {
                        menu = menu.entry("Rename Title", None, {
                            let sidebar = sidebar.clone();
                            let rename_title = rename_title.clone();
                            move |window, cx| {
                                sidebar
                                    .update(cx, |sidebar, cx| {
                                        sidebar.start_renaming_entry(
                                            ix,
                                            RenameTarget::Thread(thread_id),
                                            rename_title.clone(),
                                            window,
                                            cx,
                                        );
                                    })
                                    .ok();
                            }
                        });

                        if is_zed_thread {
                            menu = menu.entry("Regenerate Thread Title", None, {
                                let session_id = session_id.clone();
                                let sidebar = sidebar.clone();
                                let thread_workspace = thread_workspace.clone();
                                let folder_paths = folder_paths.clone();
                                move |_window, cx| {
                                    sidebar
                                        .update(cx, |sidebar, cx| {
                                            sidebar.regenerate_thread_title(
                                                &session_id,
                                                thread_id,
                                                folder_paths.clone(),
                                                thread_workspace.clone(),
                                                cx,
                                            );
                                        })
                                        .ok();
                                }
                            });
                        }

                        if can_open_as_markdown {
                            menu = menu.entry("Open Thread as Markdown", None, {
                                let session_id = session_id.clone();
                                let markdown_title = markdown_title.clone();
                                let thread_workspace = thread_workspace.clone();
                                move |window, cx| {
                                    if let Some(thread_workspace) = thread_workspace.as_ref()
                                        && let Some(panel) =
                                            thread_workspace.read(cx).panel::<AgentPanel>(cx)
                                    {
                                        let opened = panel.update(cx, |panel, cx| {
                                            panel.open_thread_as_markdown(
                                                thread_id,
                                                thread_workspace.clone(),
                                                window,
                                                cx,
                                            )
                                        });
                                        if opened {
                                            return;
                                        }
                                    }

                                    if is_zed_thread
                                        && let Some(active_workspace) = &active_workspace
                                    {
                                        Self::open_closed_native_thread_as_markdown(
                                            &session_id,
                                            markdown_title.clone(),
                                            active_workspace,
                                            window,
                                            cx,
                                        );
                                    }
                                }
                            });
                        }

                        menu.separator().entry("Archive Thread", None, {
                            let session_id = session_id.clone();
                            move |window, cx| {
                                sidebar
                                    .update(cx, |sidebar, cx| {
                                        sidebar.archive_thread(&session_id, window, cx);
                                    })
                                    .ok();
                            }
                        })
                    })
                }
            });

        sidebar_row_frame(thread_row.into_any_element(), is_selected, is_focused, cx)
    }

    fn render_terminal(
        &self,
        ix: usize,
        terminal: &TerminalEntry,
        is_active: bool,
        is_focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = ElementId::from(format!("terminal-{}", terminal.metadata.terminal_id));
        let timestamp = format_history_entry_timestamp(terminal.metadata.created_at);
        let is_hovered = self.hovered_thread_index == Some(ix);
        let sidebar_bg = if is_active {
            sidebar_row_selected_background(cx)
        } else {
            sidebar_row_background(cx)
        };
        let color = cx.theme().colors();
        let button_hover_bg = color.element_background;
        let button_active_bg = color.element_active;
        let metadata = terminal.metadata.clone();
        let workspace = terminal.workspace.clone();
        let focus_handle = self.focus_handle.clone();
        let worktrees = apply_worktree_label_mode(
            terminal.worktrees.clone(),
            cx.flag_value::<AgentThreadWorktreeLabelFlag>(),
        );
        let is_renaming =
            self.rename_target == Some(RenameTarget::Terminal(terminal.metadata.terminal_id));
        let rename_title_editor = is_renaming.then(|| self.render_rename_title_editor(cx));

        let display_title = terminal.metadata.display_title();
        let (icon_char, title, highlight_positions) =
            match split_leading_icon_char(&display_title, &terminal.highlight_positions) {
                Some((icon_char, title, positions)) => (Some(icon_char), title, positions),
                None => (None, display_title, terminal.highlight_positions.clone()),
            };

        let terminal_item = ThreadItem::new(id, title)
            .base_bg(sidebar_bg)
            .icon(IconName::Terminal)
            .when_some(icon_char, |this, icon_char| this.icon_char(icon_char))
            .worktrees(worktrees)
            .timestamp(timestamp)
            .notified(terminal.has_notification)
            .highlight_positions(highlight_positions)
            .when(is_active, |this| this.icon_color(Color::Accent))
            .hovered(is_hovered)
            .on_hover(cx.listener(move |this, is_hovered: &bool, _window, cx| {
                if *is_hovered {
                    this.hovered_thread_index = Some(ix);
                } else if this.hovered_thread_index == Some(ix) {
                    this.hovered_thread_index = None;
                }
                cx.notify();
            }))
            .when_some(rename_title_editor, |this, title_editor| {
                this.is_truncated(false).title_slot(title_editor)
            })
            .when(is_hovered && !is_renaming, |this| {
                this.action_slot(
                    IconButton::new("close-terminal", IconName::Close)
                        .hover_background(button_hover_bg)
                        .active_background(button_active_bg)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .tooltip({
                            let focus_handle = focus_handle.clone();
                            move |_window, cx| {
                                Tooltip::for_action_in(
                                    "Close Terminal",
                                    &ArchiveSelectedThread,
                                    &focus_handle,
                                    cx,
                                )
                            }
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_terminal(&metadata, &workspace, window, cx);
                        })),
                )
            })
            .on_click(cx.listener({
                let metadata = terminal.metadata.clone();
                let workspace = terminal.workspace.clone();
                move |this, _, window, cx| {
                    this.selection = None;
                    this.activate_terminal_entry(
                        metadata.clone(),
                        workspace.clone(),
                        false,
                        window,
                        cx,
                    );
                }
            }));

        let context_menu_id = SharedString::from(format!("terminal-context-menu-{ix}"));
        let terminal_id = terminal.metadata.terminal_id;
        let rename_title = terminal.metadata.editable_title();
        let sidebar = cx.weak_entity();

        let terminal_row = right_click_menu(context_menu_id)
            .trigger(move |_, _, _| terminal_item)
            .menu(move |window, cx| {
                let sidebar = sidebar.clone();
                let rename_title = rename_title.clone();
                ContextMenu::build(window, cx, move |menu, _window, _cx| {
                    menu.entry("Rename Title", None, move |window, cx| {
                        sidebar
                            .update(cx, |sidebar, cx| {
                                sidebar.start_renaming_entry(
                                    ix,
                                    RenameTarget::Terminal(terminal_id),
                                    rename_title.clone(),
                                    window,
                                    cx,
                                );
                            })
                            .ok();
                    })
                })
            });

        sidebar_row_frame(terminal_row.into_any_element(), is_active, is_focused, cx)
    }

    fn render_filter_input(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .min_w_0()
            .flex_1()
            .capture_action(
                cx.listener(|this, _: &editor::actions::Newline, window, cx| {
                    this.editor_confirm(window, cx);
                }),
            )
            .child(self.filter_editor.clone())
    }

    fn render_project_selector(
        &self,
        below_window_controls: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let multi_workspace = self.multi_workspace.upgrade();
        let workspace = self.active_workspace(cx);

        let (name, branch) = workspace
            .as_ref()
            .map(|workspace| {
                let project = workspace.read(cx).project().read(cx);
                let name = recent_projects::project_selector_name(project, cx);
                let branch = project.active_repository(cx).and_then(|repository| {
                    repository
                        .read(cx)
                        .branch
                        .as_ref()
                        .map(|branch| SharedString::from(branch.name().to_string()))
                });
                (name, branch)
            })
            .unwrap_or_default();

        let focus_handle = workspace
            .as_ref()
            .map(|workspace| workspace.read(cx).focus_handle(cx))
            .unwrap_or_else(|| cx.focus_handle());
        let workspace = workspace.map(|workspace| workspace.downgrade());
        let window_project_groups: Vec<ProjectGroupKey> = multi_workspace
            .map(|multi_workspace| multi_workspace.read(cx).project_group_keys())
            .unwrap_or_default();
        let is_open = self.project_selector_popover_handle.is_deployed();

        h_flex()
            .w_full()
            .px(px(8.))
            .pb(px(8.))
            // The window controls row already spaces the selector from the top edge; without it
            // the selector would touch the panel's border.
            .when(!below_window_controls, |this| this.pt(px(8.)))
            .child(
                PopoverMenu::new("sidebar-project-selector-menu")
                    .full_width(true)
                    .with_handle(self.project_selector_popover_handle.clone())
                    .menu(move |window, cx| {
                        workspace.as_ref().map(|workspace| {
                            RecentProjects::popover(
                                workspace.clone(),
                                window_project_groups.clone(),
                                None,
                                focus_handle.clone(),
                                window,
                                cx,
                            )
                        })
                    })
                    .trigger(
                        recent_projects::project_selector(
                            "sidebar-project-selector",
                            name,
                            branch,
                            is_open,
                            false,
                            cx,
                        )
                        .w_full(),
                    )
                    .anchor(gpui::Anchor::TopLeft),
            )
    }

    fn render_recent_projects_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let multi_workspace = self.multi_workspace.upgrade();

        let workspace = multi_workspace
            .as_ref()
            .map(|mw| mw.read(cx).workspace().downgrade());

        let focus_handle = workspace
            .as_ref()
            .and_then(|ws| ws.upgrade())
            .map(|w| w.read(cx).focus_handle(cx))
            .unwrap_or_else(|| cx.focus_handle());

        let window_project_groups: Vec<ProjectGroupKey> = multi_workspace
            .as_ref()
            .map(|mw| mw.read(cx).project_group_keys())
            .unwrap_or_default();

        let popover_handle = self.recent_projects_popover_handle.clone();

        PopoverMenu::new("sidebar-recent-projects-menu")
            .with_handle(popover_handle)
            .menu(move |window, cx| {
                workspace.as_ref().map(|ws| {
                    SidebarRecentProjects::popover(
                        ws.clone(),
                        window_project_groups.clone(),
                        focus_handle.clone(),
                        window,
                        cx,
                    )
                })
            })
            .trigger_with_tooltip(
                IconButton::new("open-project", IconName::FolderAdd)
                    .icon_size(IconSize::Small)
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent)),
                |_window, cx| Tooltip::for_action("Add Project", &OpenRecent::default(), cx),
            )
            .offset(gpui::Point {
                x: px(-2.0),
                y: px(-2.0),
            })
            .anchor(gpui::Anchor::BottomRight)
    }

    fn new_thread_in_group(
        &mut self,
        _: &NewThreadInGroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(key) = self.selected_group_key() {
            self.set_group_expanded(&key, true, cx);
            self.selection = None;
            if let Some(workspace) = self.workspace_for_group(&key, cx) {
                self.create_new_entry(&workspace, window, cx);
            } else {
                self.open_workspace_and_create_entry(
                    &key,
                    NewEntryTarget::LastCreatedKind,
                    window,
                    cx,
                );
            }
        } else if let Some(workspace) = self.active_workspace(cx) {
            self.create_new_entry(&workspace, window, cx);
        }
    }

    fn new_terminal_thread(
        &mut self,
        _: &NewTerminalThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();

        if let Some(key) = self.selected_group_key() {
            self.set_group_expanded(&key, true, cx);
            self.selection = None;
            if let Some(workspace) = self.workspace_for_group(&key, cx) {
                self.create_new_terminal(&workspace, window, cx);
            } else {
                self.open_workspace_and_create_entry(&key, NewEntryTarget::Terminal, window, cx);
            }
        } else if let Some(workspace) = self.active_workspace(cx) {
            self.create_new_terminal(&workspace, window, cx);
        }
    }

    fn remove_draft(
        &mut self,
        draft_id: ThreadId,
        workspace: &ThreadEntryWorkspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let metadata = ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(draft_id)
            .cloned();

        if let ThreadEntryWorkspace::Closed {
            folder_paths,
            project_group_key,
        } = workspace
            && self.should_load_closed_workspace_for_archive(
                folder_paths,
                project_group_key,
                metadata
                    .as_ref()
                    .and_then(|metadata| metadata.remote_connection.as_ref()),
                Some(draft_id),
                None,
                cx,
            )
        {
            self.open_workspace_for_archive(
                folder_paths.clone(),
                project_group_key.clone(),
                window,
                cx,
                move |this, workspace, window, cx| {
                    this.remove_draft(draft_id, &ThreadEntryWorkspace::Open(workspace), window, cx);
                },
            );
            return;
        }

        let draft_folder_paths = metadata
            .as_ref()
            .map(|metadata| metadata.folder_paths().clone())
            .or_else(|| match workspace {
                ThreadEntryWorkspace::Open(workspace) => {
                    Some(PathList::new(&workspace.read(cx).root_paths(cx)))
                }
                ThreadEntryWorkspace::Closed { folder_paths, .. } => Some(folder_paths.clone()),
            });
        let draft_remote_connection = metadata
            .as_ref()
            .and_then(|metadata| metadata.remote_connection.clone());
        let roots_to_archive = metadata
            .as_ref()
            .map(|metadata| {
                self.roots_to_archive_for_paths(
                    metadata.folder_paths(),
                    metadata.remote_connection.as_ref(),
                    Some(draft_id),
                    None,
                    cx,
                )
            })
            .unwrap_or_default();

        let was_active = self
            .active_entry
            .as_ref()
            .is_some_and(|entry| entry.is_active_thread(&draft_id));
        let neighbor = self
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    ListEntry::Thread(thread) if thread.metadata.thread_id == draft_id
                )
            })
            .and_then(|position| self.neighboring_activatable_entry(position));

        let workspace_to_remove = draft_folder_paths.as_ref().and_then(|folder_paths| {
            self.linked_worktree_workspace_to_remove(
                folder_paths,
                draft_remote_connection.as_ref(),
                Some(draft_id),
                None,
                &roots_to_archive,
                cx,
            )
        });
        let mut workspaces_to_remove: Vec<Entity<Workspace>> =
            workspace_to_remove.into_iter().collect();
        let close_item_tasks = self.close_items_for_archived_worktrees(
            &roots_to_archive,
            &mut workspaces_to_remove,
            window,
            cx,
        );

        let draft_workspace_removed = matches!(
            workspace,
            ThreadEntryWorkspace::Open(workspace) if workspaces_to_remove.contains(workspace)
        );
        let workspace = workspace.clone();

        self.remove_workspaces_then(
            workspaces_to_remove,
            close_item_tasks,
            window,
            cx,
            move |this, window, cx| {
                if draft_workspace_removed
                    && let Some(draft_folder_paths) = draft_folder_paths.as_ref()
                {
                    this.delete_empty_drafts_for_archive_paths(
                        draft_folder_paths,
                        draft_remote_connection.as_ref(),
                        cx,
                    );
                }
                this.remove_draft_entry(
                    draft_id,
                    &workspace,
                    was_active,
                    neighbor.as_ref(),
                    !draft_workspace_removed,
                    roots_to_archive,
                    window,
                    cx,
                );
            },
        );
    }

    fn remove_draft_entry(
        &mut self,
        draft_id: ThreadId,
        workspace: &ThreadEntryWorkspace,
        was_active: bool,
        neighbor: Option<&ActivatableEntry>,
        activate_panel_draft: bool,
        roots_to_archive: Vec<thread_worktree_archive::RootPlan>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Fallback to a neighbor thread when the discarded
        // draft was the active entry.
        let activate_panel_draft = activate_panel_draft && !(was_active && neighbor.is_some());

        let removed_from_panel = if let ThreadEntryWorkspace::Open(workspace) = workspace {
            workspace.update(cx, |workspace, cx| {
                if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                    panel.update(cx, |panel, cx| {
                        if activate_panel_draft {
                            panel.remove_thread(draft_id, window, cx);
                        } else {
                            panel.remove_thread_without_activating_draft(draft_id, window, cx);
                        }
                    });
                    true
                } else {
                    false
                }
            })
        } else {
            false
        };

        if !removed_from_panel {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.delete(draft_id, cx);
            });
        }

        self.start_detached_archive_worktree_task(roots_to_archive, cx);

        if was_active {
            self.active_entry = None;
            if !activate_panel_draft {
                if neighbor
                    .as_ref()
                    .is_some_and(|neighbor| self.activate_entry(neighbor, window, cx))
                {
                    return;
                }
                self.sync_active_entry_from_active_workspace(cx);
            }
        }

        self.update_entries(cx);
    }

    fn create_new_entry(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if workspace_path_list(workspace, cx).paths().is_empty() {
            return;
        }

        if self.should_create_terminal_for_workspace(workspace, cx) {
            self.create_new_terminal(workspace, window, cx);
        } else {
            self.create_new_thread(workspace, window, cx);
        }
    }

    fn should_create_terminal_for_workspace(
        &self,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> bool {
        workspace
            .read(cx)
            .panel::<AgentPanel>(cx)
            .is_some_and(|panel| panel.read(cx).should_create_terminal_for_new_entry(cx))
    }

    fn create_new_thread(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if workspace_path_list(workspace, cx).paths().is_empty() {
            return;
        }

        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.activate(workspace.clone(), None, window, cx);
        });

        let draft_id = workspace.update(cx, |workspace, cx| {
            let panel = workspace.panel::<AgentPanel>(cx)?;
            let draft_id = panel.update(cx, |panel, cx| {
                panel.activate_new_thread(true, AgentThreadSource::Sidebar, window, cx);
                panel.active_thread_id(cx)
            });
            workspace.focus_panel::<AgentPanel>(window, cx);
            draft_id
        });

        if let Some(draft_id) = draft_id {
            self.active_entry = Some(ActiveEntry::Thread {
                thread_id: draft_id,
                session_id: None,
                workspace: workspace.clone(),
            });
        }
    }

    fn create_new_terminal(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if workspace_path_list(workspace, cx).paths().is_empty() {
            return;
        }

        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.activate(workspace.clone(), None, window, cx);
        });

        workspace.update(cx, |workspace, cx| {
            if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                panel.update(cx, |panel, cx| {
                    panel.new_terminal(Some(workspace), AgentThreadSource::Sidebar, window, cx);
                });
            }
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
    }

    fn selected_group_key(&self) -> Option<ProjectGroupKey> {
        let ix = self.selection?;
        match self.contents.entries.get(ix) {
            Some(ListEntry::ProjectHeader { key, .. }) => Some(key.clone()),
            Some(ListEntry::Thread(_) | ListEntry::Terminal(_)) => {
                (0..ix)
                    .rev()
                    .find_map(|i| match self.contents.entries.get(i) {
                        Some(ListEntry::ProjectHeader { key, .. }) => Some(key.clone()),
                        _ => None,
                    })
            }
            _ => None,
        }
    }

    /// Return the active workspace when it belongs to the group
    /// Otherwise, return the workspace for project path.
    fn workspace_for_group(&self, key: &ProjectGroupKey, cx: &App) -> Option<Entity<Workspace>> {
        let mw = self.multi_workspace.upgrade()?;
        let mw = mw.read(cx);
        let active = mw.workspace().clone();
        let active_key = active.read(cx).project_group_key(cx);
        if active_key == *key {
            Some(active)
        } else {
            mw.workspace_for_paths(key.path_list(), key.host(), cx)
        }
    }

    /// Activates or opens a workspace for the group, preferring its last active one.
    pub(crate) fn activate_or_open_workspace_for_group(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self
            .multi_workspace
            .upgrade()
            .and_then(|mw| mw.read(cx).last_active_workspace_for_group(key, cx))
            .or_else(|| self.workspace_for_group(key, cx));
        if let Some(workspace) = workspace {
            if self.is_active_workspace(&workspace, cx) {
                return;
            }
            self.activate_workspace(&workspace, window, cx);
        } else {
            self.open_workspace_for_group(key, window, cx);
        }
        self.selection = None;
        self.active_entry = None;
    }

    fn active_project_group_key(&self, cx: &App) -> Option<ProjectGroupKey> {
        let multi_workspace = self.multi_workspace.upgrade()?;
        let multi_workspace = multi_workspace.read(cx);
        Some(multi_workspace.project_group_key_for_workspace(multi_workspace.workspace(), cx))
    }

    fn active_project_header_position(&self, cx: &App) -> Option<usize> {
        let active_key = self.active_project_group_key(cx)?;
        self.contents
            .project_header_indices
            .iter()
            .position(|&entry_ix| {
                matches!(
                    &self.contents.entries[entry_ix],
                    ListEntry::ProjectHeader { key, .. } if *key == active_key
                )
            })
    }

    fn cycle_project_impl(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let header_count = self.contents.project_header_indices.len();
        if header_count == 0 {
            return;
        }

        let current_pos = self.active_project_header_position(cx);

        let next_pos = match current_pos {
            Some(pos) => {
                if forward {
                    (pos + 1) % header_count
                } else {
                    (pos + header_count - 1) % header_count
                }
            }
            None => 0,
        };

        let header_entry_ix = self.contents.project_header_indices[next_pos];
        let Some(ListEntry::ProjectHeader { key, .. }) = self.contents.entries.get(header_entry_ix)
        else {
            return;
        };
        let key = key.clone();

        // Uncollapse the target group so that threads become visible.
        self.set_group_expanded(&key, true, cx);

        if let Some(workspace) = self.multi_workspace.upgrade().and_then(|mw| {
            mw.read(cx)
                .workspace_for_paths(key.path_list(), key.host(), cx)
        }) {
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.activate(workspace, None, window, cx);
                multi_workspace.retain_active_workspace(cx);
            });
        } else {
            self.open_workspace_for_group(&key, window, cx);
        }
    }

    fn on_next_project(&mut self, _: &NextProject, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_project_impl(true, window, cx);
    }

    fn on_previous_project(
        &mut self,
        _: &PreviousProject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_project_impl(false, window, cx);
    }

    fn cycle_thread_impl(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let thread_indices: Vec<usize> = self
            .contents
            .entries
            .iter()
            .enumerate()
            .filter_map(|(ix, entry)| match entry {
                ListEntry::Thread(_) | ListEntry::Terminal(_) => Some(ix),
                _ => None,
            })
            .collect();

        if thread_indices.is_empty() {
            return;
        }

        let current_thread_pos = self.active_entry.as_ref().and_then(|active| {
            thread_indices
                .iter()
                .position(|&ix| active.matches_entry(&self.contents.entries[ix]))
        });

        let next_pos = match current_thread_pos {
            Some(pos) => {
                let count = thread_indices.len();
                if forward {
                    (pos + 1) % count
                } else {
                    (pos + count - 1) % count
                }
            }
            None => 0,
        };

        let entry_ix = thread_indices[next_pos];
        match &self.contents.entries[entry_ix] {
            ListEntry::Thread(thread) => {
                let metadata = thread.metadata.clone();
                match &thread.workspace {
                    ThreadEntryWorkspace::Open(workspace) => {
                        let workspace = workspace.clone();
                        self.activate_thread(metadata, &workspace, true, window, cx);
                    }
                    ThreadEntryWorkspace::Closed {
                        folder_paths,
                        project_group_key,
                    } => {
                        let folder_paths = folder_paths.clone();
                        let project_group_key = project_group_key.clone();
                        self.open_workspace_and_activate_thread(
                            metadata,
                            folder_paths,
                            &project_group_key,
                            window,
                            cx,
                        );
                    }
                }
            }
            ListEntry::Terminal(terminal) => {
                let metadata = terminal.metadata.clone();
                let workspace = terminal.workspace.clone();
                self.activate_terminal_entry(metadata, workspace, true, window, cx);
            }
            ListEntry::ProjectHeader { .. } => {}
        }
    }

    fn on_next_thread(&mut self, _: &NextThread, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_thread_impl(true, window, cx);
    }

    fn on_previous_thread(
        &mut self,
        _: &PreviousThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_thread_impl(false, window, cx);
    }

    fn render_no_results(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let has_query = self.has_filter_query(cx);
        let message = if has_query {
            "No threads match your search."
        } else {
            "No threads yet"
        };

        v_flex()
            .id("sidebar-no-results")
            .p_4()
            .size_full()
            .items_center()
            .justify_center()
            .child(
                Label::new(message)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        ProjectEmptyState::new(
            "Threads Sidebar",
            self.focus_handle(cx),
            KeyBinding::for_action(&workspace::Open::default(), cx),
        )
        .on_open_project(|_, window, cx| {
            let side = match AgentSettings::get_global(cx).sidebar_side() {
                SidebarSide::Left => "left",
                SidebarSide::Right => "right",
            };
            telemetry::event!("Sidebar Add Project Clicked", side = side);
            window.dispatch_action(
                Open {
                    create_new_window: Some(false),
                }
                .boxed_clone(),
                cx,
            );
        })
        .on_clone_repo(|_, window, cx| {
            window.dispatch_action(git::Clone.boxed_clone(), cx);
        })
    }

    fn render_sidebar_header(
        &self,
        no_open_projects: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let has_query = self.has_filter_query(cx);
        let sidebar_on_left = self.side(cx) == SidebarSide::Left;

        let window_controls = platform_title_bar::render_panel_window_controls_row(
            sidebar_on_left,
            Box::new(CloseWindow),
            window,
            cx,
        );

        let filter_focused = self.filter_editor.focus_handle(cx).is_focused(window);
        let below_window_controls = window_controls.is_some();

        v_flex()
            .flex_none()
            .children(window_controls)
            .child(self.render_project_selector(below_window_controls, cx))
            .when(!no_open_projects, |this| {
                this.child(
                    HeaderBar::new("sidebar-search-header")
                        .child(
                            text_field(filter_focused, cx)
                                .flex_1()
                                .h(DynamicSpacing::Base28.px(cx))
                                .pl(DynamicSpacing::Base10.px(cx))
                                .pr(DynamicSpacing::Base04.px(cx))
                                .gap(DynamicSpacing::Base08.px(cx))
                                .child(
                                    Icon::new(IconName::MagnifyingGlass)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(self.render_filter_input(cx))
                                .when(!has_query && !filter_focused, |this| {
                                    this.child(KeyBinding::for_action(&FocusSidebarFilter, cx))
                                })
                                .when(has_query, |this| {
                                    this.child(
                                        IconButton::new("clear_filter", IconName::Close)
                                            .icon_size(IconSize::Small)
                                            .tooltip(Tooltip::text("Clear Search"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.reset_filter_editor_text(window, cx);
                                                this.update_entries(cx);
                                            })),
                                    )
                                }),
                        )
                        .end_child(self.render_header_new_thread_button(cx)),
                )
            })
    }

    /// The thread list's primary action. It creates the thread where `NewThreadInGroup` would:
    /// in the selected project group, or the active workspace when nothing is selected.
    fn render_header_new_thread_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let focus_handle = self.focus_handle.clone();
        let side = DynamicSpacing::Base28.px(cx);
        primary_action_button("sidebar-header-new-thread", true, cx)
            .w(side)
            .aria_label("New Thread")
            .child(
                Icon::new(IconName::Plus)
                    .size(IconSize::Small)
                    .color(Color::Custom(cx.theme().colors().text)),
            )
            .tooltip(move |_window, cx| {
                Tooltip::for_action_in("New Thread", &NewThreadInGroup, &focus_handle, cx)
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.new_thread_in_group(&NewThreadInGroup, window, cx);
            }))
    }

    fn render_sidebar_toggle_button(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let on_right = AgentSettings::get_global(_cx).sidebar_side() == SidebarSide::Right;

        sidebar_side_context_menu("sidebar-toggle-menu", _cx)
            .anchor(if on_right {
                gpui::Anchor::BottomRight
            } else {
                gpui::Anchor::BottomLeft
            })
            .attach(if on_right {
                gpui::Anchor::TopRight
            } else {
                gpui::Anchor::TopLeft
            })
            .trigger(move |_is_active, _window, _cx| {
                let icon = if on_right {
                    IconName::ThreadsSidebarRightOpen
                } else {
                    IconName::ThreadsSidebarLeftOpen
                };
                IconButton::new("sidebar-close-toggle", icon)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::element(move |_window, cx| {
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .justify_between()
                                    .child(Label::new("Toggle Sidebar"))
                                    .child(KeyBinding::for_action(&ToggleWorkspaceSidebar, cx)),
                            )
                            .child(
                                h_flex()
                                    .pt_1()
                                    .gap_2()
                                    .border_t_1()
                                    .border_color(cx.theme().colors().border_variant)
                                    .justify_between()
                                    .child(Label::new("Focus Sidebar"))
                                    .child(KeyBinding::for_action(&FocusWorkspaceSidebar, cx)),
                            )
                            .into_any_element()
                    }))
                    .on_click(|_, window, cx| {
                        if let Some(multi_workspace) = window.root::<MultiWorkspace>().flatten() {
                            multi_workspace.update(cx, |multi_workspace, cx| {
                                multi_workspace.close_sidebar(window, cx);
                            });
                        }
                    })
            })
    }

    fn render_sidebar_bottom_bar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_archive = matches!(self.view, SidebarView::Archive(..));
        let is_devices = matches!(self.view, SidebarView::Devices);
        let on_right = self.side(cx) == SidebarSide::Right;

        v_flex()
            .when(is_devices, |this| {
                this.child(self.render_device_toolbar(cx))
            })
            .when(!self.devices_only, |this| {
                let view_controls = h_flex()
                    .gap(HeaderBar::slot_gap(cx))
                    .child(self.render_sidebar_toggle_button(cx))
                    .child(
                        IconButton::new("history", IconName::Clock)
                            .icon_size(IconSize::Small)
                            .toggle_state(is_archive)
                            .tooltip(move |_, cx| {
                                let label = if is_archive {
                                    "Hide Thread History"
                                } else {
                                    "Show Thread History"
                                };
                                Tooltip::for_action(label, &ToggleThreadHistory, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_archive(&ToggleThreadHistory, window, cx);
                            })),
                    )
                    .into_any_element();
                let recent_projects = self.render_recent_projects_button(cx).into_any_element();
                // The bar mirrors with the sidebar so its controls always hug the window's
                // outer edge and the recent-projects button the inner one.
                let (start, end) = match on_right {
                    false => (view_controls, recent_projects),
                    true => (recent_projects, view_controls),
                };

                // Collapsed groups do not load their threads, so this counts the threads
                // the list is showing rather than every thread the groups hold.
                let shown_thread_count = (!is_archive).then(|| {
                    self.contents
                        .entries
                        .iter()
                        .filter(|entry| {
                            matches!(entry, ListEntry::Thread(thread) if thread.draft.is_none())
                        })
                        .count()
                });

                this.child(
                    HeaderBar::footer("sidebar-bottom-bar")
                        .start_child(start)
                        .when_some(shown_thread_count, |this, count| {
                            let label = if count == 1 {
                                "1 thread".to_string()
                            } else {
                                format!("{count} threads")
                            };
                            this.child(
                                Label::new(label)
                                    .size(LabelSize::Small)
                                    .color(Color::Placeholder)
                                    .single_line(),
                            )
                        })
                        .end_child(end),
                )
            })
    }

    fn active_workspace(&self, cx: &App) -> Option<Entity<Workspace>> {
        self.multi_workspace
            .upgrade()
            .map(|w| w.read(cx).workspace().clone())
    }

    /// One toolbar serves both platforms: same tools, same order, same icons, so switching
    /// tabs never moves a control. That constrains it to tools both platforms can actually
    /// perform — back, app switcher and dev menu are Android-only and so are absent.
    fn render_device_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_android = self.device_platform == DevicePlatform::Android;
        let device_ready = if is_android {
            self.android_sdk_manager.as_ref().is_some_and(|manager| {
                matches!(
                    manager.read(cx).state(),
                    AndroidSdkState::EmulatorRunning { .. }
                )
            })
        } else {
            self.ios_device_discovery_task.is_none() && self.selected_ios_device_udid.is_some()
        };

        let start_expo = primary_action_button("device-start-expo", device_ready, cx)
            .h(DEVICE_TOOL_SIZE)
            .px(DynamicSpacing::Base12.px(cx))
            .aria_label(t!("sidebar.device_toolbar.start_expo"))
            .tooltip(Tooltip::text(t!("sidebar.device_toolbar.start_expo")))
            .child(
                Icon::new(IconName::PlayFilled)
                    .size(IconSize::XSmall)
                    .color(Color::Custom(cx.theme().colors().text)),
            )
            .child(
                Label::new(t!("sidebar.device_toolbar.run"))
                    .size(LabelSize::Small)
                    .weight(FontWeight::SEMIBOLD)
                    .color(Color::Custom(cx.theme().colors().text)),
            )
            .when(device_ready, |this| {
                this.on_click(cx.listener(move |this, _, window, cx| {
                    let Some(workspace) = this.active_workspace(cx) else {
                        return;
                    };
                    if is_android {
                        this.start_expo_android(&workspace, window, cx);
                    } else {
                        this.start_expo_ios(&workspace, window, cx);
                    }
                }))
            });

        let build = device_toolbar_button(
            "device-build",
            IconName::ToolHammer,
            t!("sidebar.device_toolbar.build_app"),
            device_ready,
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            let Some(workspace) = this.active_workspace(cx) else {
                return;
            };
            if is_android {
                this.build_expo_android(&workspace, window, cx);
            } else {
                this.build_expo_ios(&workspace, window, cx);
            }
        }));

        let home = device_toolbar_button(
            "device-home",
            IconName::Circle,
            t!("sidebar.device_toolbar.home"),
            device_ready,
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            if is_android {
                this.with_android_sdk_manager(cx, |manager, cx| {
                    manager.send_keyevent(android_sdk::KEYCODE_HOME, cx)
                });
            } else if let Some(workspace) = this.active_workspace(cx) {
                this.return_ios_simulator_to_home(&workspace, window, cx);
            }
        }));

        let screenshot = device_toolbar_button(
            "device-screenshot",
            IconName::Image,
            t!("sidebar.device_toolbar.screenshot"),
            device_ready,
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            let Some(workspace) = this.active_workspace(cx) else {
                return;
            };
            if is_android {
                this.screenshot_android_emulator(&workspace, cx);
            } else {
                this.screenshot_ios_simulator(&workspace, window, cx);
            }
        }));

        let copy_identifier = device_toolbar_button(
            "device-copy-id",
            IconName::Copy,
            t!("sidebar.device_toolbar.copy_id"),
            device_ready && self.device_identifier(cx).is_some(),
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.copy_device_identifier(cx);
        }));

        let open_installed_app = device_toolbar_button(
            "device-open-installed-app",
            IconName::ArrowUpRight,
            t!("sidebar.device_toolbar.open_installed_app"),
            device_ready,
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            let Some(workspace) = this.active_workspace(cx) else {
                return;
            };
            if is_android {
                this.launch_installed_expo_android(&workspace, cx);
            } else {
                this.launch_installed_expo_ios(&workspace, window, cx);
            }
        }));

        // Power is destructive, so it sits last, on the far side of the bar from Run.
        let power = device_toolbar_button(
            "device-power",
            IconName::Power,
            t!("sidebar.device_toolbar.power_off"),
            device_ready,
        )
        .icon_color(Color::Error)
        .on_click(cx.listener(move |this, _, window, cx| {
            if is_android {
                this.with_android_sdk_manager(cx, |manager, cx| manager.stop_emulator(cx));
            } else {
                this.shutdown_ios_simulator(window, cx);
            }
        }));

        HeaderBar::footer("device-toolbar")
            // The panel can be dragged down to `MIN_WIDTH`, which is narrower than the row of
            // tools, so the row is allowed to wrap and the bar to grow with it. Each divider
            // travels with the group after it, so a wrapped row never starts on a loose line.
            .wrapping(true)
            .child(
                h_flex()
                    .py(DynamicSpacing::Base04.px(cx))
                    .gap(DynamicSpacing::Base04.px(cx))
                    .flex_wrap()
                    .child(start_expo)
                    .child(toolbar_group(cx).child(build))
                    .child(toolbar_group(cx).child(home).child(screenshot))
                    .child(
                        toolbar_group(cx)
                            .child(copy_identifier)
                            .child(open_installed_app),
                    ),
            )
            .end_child(
                h_flex()
                    .gap(DynamicSpacing::Base02.px(cx))
                    .child(self.render_device_settings_menu(device_ready, cx))
                    .child(power),
            )
    }

    /// How the platform's own tools address the running device: the adb serial on Android
    /// (`emulator-5554`), the simulator UDID on iOS. That is what a command line pasted next
    /// to `adb -s` or `xcrun simctl` expects.
    fn device_identifier(&self, cx: &App) -> Option<String> {
        match self.device_platform {
            DevicePlatform::Android => self
                .android_sdk_manager
                .as_ref()
                .and_then(|manager| manager.read(cx).running_serial().map(str::to_string)),
            DevicePlatform::Ios => self.selected_ios_device_udid.clone(),
        }
    }

    fn copy_device_identifier(&mut self, cx: &mut Context<Self>) {
        let Some(identifier) = self.device_identifier(cx) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(identifier.clone()));

        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            show_device_toast(
                workspace,
                t!("sidebar.device_toolbar.id_copied", identifier = identifier),
                cx,
            );
        });
    }

    /// Device settings, kept apart from the controls on the left because they configure the
    /// device rather than act on it.
    fn render_device_settings_menu(
        &self,
        device_ready: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let menu_builder = self.device_settings_menu_builder(cx);
        let this = cx.weak_entity();
        PopoverMenu::new("device-settings-menu")
            .menu(move |window, cx| menu_builder(window, cx))
            .on_open(Rc::new(move |window, cx| {
                this.update(cx, |this, cx| this.refresh_device_appearance(window, cx))
                    .log_err();
            }))
            .trigger_with_tooltip(
                IconButton::new("device-settings", IconName::Settings)
                    .icon_size(IconSize::Small)
                    .size(ButtonSize::Medium)
                    .height(DEVICE_TOOL_SIZE.into())
                    .width(DEVICE_TOOL_SIZE)
                    // The popover toggles the button while its menu is open; this is what
                    // makes the open state read as the active tool.
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .disabled(!device_ready),
                Tooltip::text(t!("sidebar.device_settings.tooltip")),
            )
            .anchor(gpui::Anchor::BottomRight)
            .with_handle(self.device_settings_menu_handle.clone())
    }

    /// The menu captures the toggle states instead of reading the sidebar while it builds,
    /// because a refresh rebuilds it from inside a sidebar update.
    fn device_settings_menu_builder(
        &self,
        cx: &Context<Self>,
    ) -> Rc<dyn Fn(&mut Window, &mut App) -> Option<Entity<ContextMenu>>> {
        let this = cx.weak_entity();
        let software_keyboard_visible = self.device_software_keyboard_visible;
        let dark_appearance = self.device_dark_appearance;
        Rc::new(move |window, cx| {
            let this = this.clone();
            Some(ContextMenu::build(window, cx, move |menu, _window, _cx| {
                let location_owner = this.clone();
                let appearance_owner = this.clone();
                let keyboard_owner = this;
                menu.sectioned()
                    .header(t!("sidebar.device_settings.simulation"))
                    .item(
                        ContextMenuEntry::new(t!("sidebar.device_settings.change_location"))
                            .icon(IconName::LocationEdit)
                            .handler(move |window, cx| {
                                location_owner
                                    .update(cx, |this, cx| {
                                        this.show_device_location_modal(window, cx);
                                    })
                                    .log_err();
                            }),
                    )
                    .item(
                        ContextMenuEntry::new(t!("sidebar.device_settings.dark_appearance"))
                            .icon(IconName::Moon)
                            .toggleable(IconPosition::End, dark_appearance)
                            .handler(move |_window, cx| {
                                appearance_owner
                                    .update(cx, |this, cx| {
                                        this.toggle_device_dark_appearance(cx);
                                    })
                                    .log_err();
                            }),
                    )
                    .separator()
                    .header(t!("sidebar.device_settings.input"))
                    .item(
                        ContextMenuEntry::new(t!("sidebar.device_settings.show_keyboard"))
                            .icon(IconName::Keyboard)
                            .toggleable(IconPosition::End, software_keyboard_visible)
                            .handler(move |window, cx| {
                                keyboard_owner
                                    .update(cx, |this, cx| {
                                        this.toggle_device_software_keyboard(window, cx);
                                    })
                                    .log_err();
                            }),
                    )
            }))
        })
    }

    fn show_device_location_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let initial = self.device_location;
        let this = cx.weak_entity();
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                let this = this.clone();
                DeviceLocationModal::new(
                    initial,
                    move |location, _window, cx| {
                        this.update(cx, |this, cx| {
                            this.set_device_location(location, cx);
                        })
                        .log_err();
                    },
                    window,
                    cx,
                )
            });
        });
    }

    fn set_device_location(&mut self, location: DeviceLocation, cx: &mut Context<Self>) {
        self.device_location = Some(location);
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let workspace = workspace.downgrade();

        let task = if self.device_platform == DevicePlatform::Android {
            let Some(manager) = self.android_sdk_manager.as_ref() else {
                return;
            };
            manager
                .read(cx)
                .set_location(location.latitude, location.longitude, cx)
        } else {
            let Some(udid) = self.selected_ios_device_udid.clone() else {
                self.ios_simulator_error = Some(t!("sidebar.ios.select_booted_simulator"));
                cx.notify();
                return;
            };
            cx.background_spawn(async move {
                let output = smol::process::Command::new("xcrun")
                    .args([
                        "simctl",
                        "location",
                        &udid,
                        "set",
                        &format!("{},{}", location.latitude, location.longitude),
                    ])
                    .output()
                    .await
                    .with_context(|| {
                        t!(
                            "sidebar.errors.command_run_failed",
                            command = "xcrun simctl location"
                        )
                    })?;
                anyhow::ensure!(
                    output.status.success(),
                    t!(
                        "sidebar.errors.command_failed",
                        command = "xcrun simctl location",
                        details = String::from_utf8_lossy(&output.stderr).trim()
                    )
                );
                Ok(())
            })
        };

        cx.spawn(async move |_this, cx| {
            let result = task.await;
            workspace
                .update(cx, |workspace, cx| match result {
                    Ok(()) => show_device_toast(
                        workspace,
                        t!(
                            "sidebar.device_settings.location_set",
                            latitude = location.latitude,
                            longitude = location.longitude
                        ),
                        cx,
                    ),
                    Err(error) => show_device_toast(
                        workspace,
                        t!(
                            "sidebar.device_settings.location_failed",
                            error = format!("{error:#}")
                        ),
                        cx,
                    ),
                })
                .log_err();
        })
        .detach();
    }

    /// Both platforms drop their on-screen keyboard as soon as a hardware keyboard is
    /// attached, and the host keyboard always counts as one, so an embedded device never shows
    /// the keyboard an app actually ships with. Forcing it back is a per-device setting rather
    /// than a one-shot command, which is why this is a toggle: Android keeps typing from the
    /// Mac working alongside the IME, while iOS has to report the hardware keyboard as
    /// detached, exactly like Simulator.app's "Connect Hardware Keyboard".
    fn toggle_device_software_keyboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let visible = !self.device_software_keyboard_visible;
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };

        let task = if self.device_platform == DevicePlatform::Android {
            let Some(manager) = self.android_sdk_manager.as_ref() else {
                return;
            };
            manager.read(cx).set_software_keyboard_visible(visible, cx)
        } else {
            let Some(udid) = self.selected_ios_device_udid.clone() else {
                self.ios_simulator_error = Some(t!("sidebar.ios.select_booted_simulator"));
                cx.notify();
                return;
            };

            #[cfg(target_os = "macos")]
            let result = window.set_simulator_hardware_keyboard_enabled(&udid, !visible);

            #[cfg(not(target_os = "macos"))]
            let result = {
                let _ = (udid, window);
                Err(anyhow::anyhow!(t!("sidebar.ios.macos_only")))
            };

            Task::ready(result)
        };

        self.device_software_keyboard_visible = visible;
        cx.notify();

        let workspace = workspace.downgrade();
        cx.spawn(async move |this, cx| {
            let message = match task.await {
                Ok(()) if visible => t!("sidebar.device_settings.keyboard_shown"),
                Ok(()) => t!("sidebar.device_settings.keyboard_hidden"),
                Err(error) => {
                    this.update(cx, |this, cx| {
                        this.device_software_keyboard_visible = !visible;
                        cx.notify();
                    })
                    .log_err();
                    t!(
                        "sidebar.device_settings.keyboard_failed",
                        error = format!("{error:#}")
                    )
                }
            };
            workspace
                .update(cx, |workspace, cx| {
                    show_device_toast(workspace, message, cx)
                })
                .log_err();
        })
        .detach();
    }

    fn device_dark_appearance_task(&self, cx: &App) -> Option<Task<anyhow::Result<bool>>> {
        match self.device_platform {
            DevicePlatform::Android => {
                let manager = self.android_sdk_manager.as_ref()?;
                Some(manager.read(cx).dark_appearance(cx))
            }
            DevicePlatform::Ios => {
                let udid = self.selected_ios_device_udid.clone()?;
                Some(cx.background_spawn(async move {
                    let output = simctl_appearance(&udid, None).await?;
                    Ok(output.trim() == "dark")
                }))
            }
        }
    }

    fn refresh_device_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(task) = self.device_dark_appearance_task(cx) else {
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            let dark = task.await?;
            let open_menu = this.update(cx, |this, cx| {
                if this.device_dark_appearance == dark {
                    return None;
                }
                this.device_dark_appearance = dark;
                cx.notify();
                this.device_settings_menu_handle.is_deployed().then(|| {
                    (
                        this.device_settings_menu_handle.clone(),
                        this.device_settings_menu_builder(cx),
                    )
                })
            })?;
            // Rebuilding runs the menu's on-open hook, which updates the sidebar, so it has to
            // happen outside the update above.
            if let Some((handle, menu_builder)) = open_menu {
                cx.update(|window, cx| handle.refresh_menu(window, cx, menu_builder))?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn toggle_device_dark_appearance(&mut self, cx: &mut Context<Self>) {
        let dark = !self.device_dark_appearance;
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };

        let task = match self.device_platform {
            DevicePlatform::Android => {
                let Some(manager) = self.android_sdk_manager.as_ref() else {
                    return;
                };
                manager.read(cx).set_dark_appearance(dark, cx)
            }
            DevicePlatform::Ios => {
                let Some(udid) = self.selected_ios_device_udid.clone() else {
                    self.ios_simulator_error = Some(t!("sidebar.ios.select_booted_simulator"));
                    cx.notify();
                    return;
                };
                cx.background_spawn(async move {
                    simctl_appearance(&udid, Some(if dark { "dark" } else { "light" })).await?;
                    Ok(())
                })
            }
        };

        self.device_dark_appearance = dark;
        cx.notify();

        let workspace = workspace.downgrade();
        cx.spawn(async move |this, cx| {
            let message = match task.await {
                Ok(()) if dark => t!("sidebar.device_settings.dark_enabled"),
                Ok(()) => t!("sidebar.device_settings.light_enabled"),
                Err(error) => {
                    this.update(cx, |this, cx| {
                        this.device_dark_appearance = !dark;
                        cx.notify();
                    })
                    .log_err();
                    t!(
                        "sidebar.device_settings.appearance_failed",
                        error = format!("{error:#}")
                    )
                }
            };
            workspace
                .update(cx, |workspace, cx| {
                    show_device_toast(workspace, message, cx)
                })
                .log_err();
        })
        .detach();
    }

    fn show_thread_import_modal(
        &mut self,
        source: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        telemetry::event!(
            "Agent Threads Import Clicked",
            source = source,
            side = match self.side(cx) {
                SidebarSide::Left => "left",
                SidebarSide::Right => "right",
            }
        );

        let Some(active_workspace) = self.active_workspace(cx) else {
            return;
        };

        let Some(agent_registry_store) = AgentRegistryStore::try_global(cx) else {
            return;
        };

        let agent_server_store = active_workspace
            .read(cx)
            .project()
            .read(cx)
            .agent_server_store()
            .clone();

        let workspace_handle = active_workspace.downgrade();
        let multi_workspace = self.multi_workspace.clone();

        active_workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                ThreadImportModal::new(
                    agent_server_store,
                    agent_registry_store,
                    workspace_handle.clone(),
                    multi_workspace.clone(),
                    window,
                    cx,
                )
            });
        });
    }

    fn should_render_acp_import_onboarding(&self, cx: &App) -> bool {
        let has_external_agents = self
            .active_workspace(cx)
            .map(|ws| {
                ws.read(cx)
                    .project()
                    .read(cx)
                    .agent_server_store()
                    .read(cx)
                    .has_external_agents()
            })
            .unwrap_or(false);

        has_external_agents && !AcpThreadImportOnboarding::dismissed(cx)
    }

    fn render_acp_import_onboarding(
        &mut self,
        verbose_labels: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let on_import = cx.listener(|this, _, window, cx| {
            this.show_archive(window, cx);
            this.show_thread_import_modal("external_agent_onboarding", window, cx);
        });
        render_import_onboarding_banner(
            "acp",
            "Looking for threads from external agents?",
            "Import threads from agents like Claude Agent, Codex, and more, whether started in Asylum or another client.",
            if verbose_labels {
                "Import Threads from External Agents"
            } else {
                "Import Threads"
            },
            |_, _window, cx| AcpThreadImportOnboarding::dismiss(cx),
            on_import,
            cx,
        )
    }

    fn should_render_cross_channel_import_onboarding(&self, cx: &App) -> bool {
        !CrossChannelImportOnboarding::dismissed(cx)
            && !self.cross_channel_import_channels.is_empty()
    }

    fn render_cross_channel_import_onboarding(
        &mut self,
        verbose_labels: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let channel_names = self
            .cross_channel_import_channels
            .iter()
            .map(SharedString::as_str)
            .join(" and ");

        let description = format!(
            "Import threads from {} to continue where you left off.",
            channel_names
        );

        let on_import = cx.listener(|this, _, _window, cx| {
            telemetry::event!(
                "Agent Threads Import Clicked",
                source = "cross_channel_onboarding",
                side = match this.side(cx) {
                    SidebarSide::Left => "left",
                    SidebarSide::Right => "right",
                }
            );
            CrossChannelImportOnboarding::dismiss(cx);
            if let Some(workspace) = this.active_workspace(cx) {
                workspace.update(cx, |workspace, cx| {
                    import_threads_from_other_channels(workspace, cx);
                });
            }
        });
        render_import_onboarding_banner(
            "channel",
            "Threads found from other channels",
            description,
            if verbose_labels {
                "Import Threads from Other Channels"
            } else {
                "Import Threads"
            },
            |_, _window, cx| CrossChannelImportOnboarding::dismiss(cx),
            on_import,
            cx,
        )
    }

    fn toggle_archive(
        &mut self,
        _: &ToggleThreadHistory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &self.view {
            SidebarView::Archive(_) => self.show_thread_list(window, cx),
            SidebarView::ThreadList | SidebarView::Devices => self.show_archive(window, cx),
        }
    }

    fn show_devices_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.view = SidebarView::Devices;
        self._subscriptions.clear();
        if self.ios_simulator_started {
            self.refresh_ios_devices(window, cx);
        }
        self.focus_handle.focus(window, cx);
        self.serialize(cx);
        cx.notify();
    }

    #[cfg(target_os = "macos")]
    fn refresh_ios_devices(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_ios_devices(None, window, cx);
    }

    /// Lists the available simulators and, when `boot_udid` is set, boots that
    /// device and lists again so the view connects to a display that is
    /// already producing frames.
    ///
    /// With no `boot_udid` and nothing booted, the device that ends up
    /// selected is booted anyway: reaching this view is a request to see a
    /// simulator, not just to enumerate them.
    #[cfg(target_os = "macos")]
    fn sync_ios_devices(
        &mut self,
        boot_udid: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ios_device_discovery_task.is_some() {
            return;
        }

        self.ios_busy_message = Some(t!("sidebar.ios.searching"));
        cx.notify();

        let this = cx.weak_entity();
        self.ios_device_discovery_task = Some(window.spawn(cx, async move |cx| {
            let mut devices = cx.background_spawn(list_ios_simulators()).await;

            // Adopting the list before booting lets the picker show the real
            // device names while the boot is still running.
            let boot_udid = this
                .update_in(cx, |this, window, cx| {
                    let Ok(devices) = devices.as_ref() else {
                        return None;
                    };
                    this.adopt_ios_devices(devices.clone(), window, cx);
                    boot_udid
                        .or_else(|| this.selected_ios_device_udid.clone())
                        .filter(|udid| !this.is_ios_device_booted(udid))
                })
                .ok()
                .flatten();

            if let Some(udid) = boot_udid {
                this.update(cx, |this, cx| {
                    this.ios_busy_message = Some(match this.ios_device(&udid) {
                        Some(device) => t!("sidebar.ios.booting_device", name = device.name),
                        None => t!("sidebar.ios.booting"),
                    });
                    cx.notify();
                })
                .log_err();

                let booted = cx
                    .background_spawn({
                        let udid = udid.clone();
                        async move { boot_ios_simulator(&udid).await }
                    })
                    .await;
                match booted {
                    // The device's state changed, so the list has to be read again.
                    Ok(()) => devices = cx.background_spawn(list_ios_simulators()).await,
                    Err(error) => devices = Err(error.context(t!("sidebar.ios.boot_failed"))),
                }
            }

            this.update_in(cx, |this, window, cx| {
                this.ios_device_discovery_task = None;
                this.ios_busy_message = None;
                match devices {
                    Ok(devices) => this.adopt_ios_devices(devices, window, cx),
                    Err(error) => {
                        this.ios_simulator_error =
                            Some(format!("Simuladores iOS indisponíveis: {error:#}").into());
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    /// Replaces the known device list, keeping the current selection when it
    /// survived and falling back to the default device when it did not.
    #[cfg(target_os = "macos")]
    fn adopt_ios_devices(
        &mut self,
        devices: Vec<IosSimulatorDevice>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selected_device_is_available = self
            .selected_ios_device_udid
            .as_ref()
            .is_some_and(|udid| devices.iter().any(|device| &device.udid == udid));
        if !selected_device_is_available {
            self.remove_ios_simulator_view(window);
            self.selected_ios_device_udid =
                default_ios_device(&devices).map(|device| device.udid.clone());
        }
        self.ios_devices = devices;
        self.ios_simulator_error = None;
        self.ios_failed_device_udid = None;
        cx.notify();
    }

    fn ios_device(&self, udid: &str) -> Option<&IosSimulatorDevice> {
        self.ios_devices.iter().find(|device| device.udid == udid)
    }

    fn is_ios_device_booted(&self, udid: &str) -> bool {
        self.ios_device(udid)
            .is_some_and(IosSimulatorDevice::is_booted)
    }

    #[cfg(not(target_os = "macos"))]
    fn refresh_ios_devices(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    fn select_ios_device(&mut self, udid: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_ios_device_udid.as_deref() == Some(udid.as_str()) {
            return;
        }

        self.remove_ios_simulator_view(window);
        self.selected_ios_device_udid = Some(udid.clone());
        self.ios_simulator_error = None;
        self.ios_failed_device_udid = None;
        cx.notify();

        #[cfg(target_os = "macos")]
        if !self.is_ios_device_booted(&udid) {
            self.sync_ios_devices(Some(udid), window, cx);
        }
    }

    /// Shows `device` in this instance and starts it, as picking it in the instance's own
    /// controls would. An agent asks for a device to see it, so it is booted right away.
    fn open_device_for_agent(
        &mut self,
        device: device_toolkit::AgentDevice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match device {
            device_toolkit::AgentDevice::Ios { udid } => {
                self.show_device_instance_kind(DeviceInstanceKind::Ios, window, cx);
                self.ios_simulator_started = true;
                // A "simulator stopped" left on screen would end the agent's wait for the
                // device it is about to boot.
                self.ios_simulator_error = None;
                self.ios_failed_device_udid = None;
                self.ios_reboot_watch_task = None;
                if self.selected_ios_device_udid.as_deref() != Some(udid.as_str()) {
                    self.select_ios_device(udid, window, cx);
                } else if !self.is_ios_device_booted(&udid) {
                    #[cfg(target_os = "macos")]
                    self.sync_ios_devices(Some(udid), window, cx);
                }
            }
            device_toolkit::AgentDevice::Android { avd } => {
                self.show_device_instance_kind(DeviceInstanceKind::Android, window, cx);
                self.with_android_sdk_manager(cx, |manager, cx| {
                    manager.select_avd(avd, cx);
                    if !matches!(
                        manager.state(),
                        AndroidSdkState::EmulatorRunning { .. } | AndroidSdkState::EmulatorBooting
                    ) {
                        manager.boot_emulator(cx);
                    }
                });
            }
        }
        cx.notify();
    }

    /// Hides the simulator's native view without destroying it. Reconnecting
    /// SimulatorKit to the same device in the same process does not reliably
    /// produce frames again, so views are kept alive and re-shown by
    /// `sync_ios_simulator_view` instead of being recreated.
    fn hide_ios_simulator_view(&mut self, window: &mut Window) {
        self.ios_view_hide_epoch = self.ios_view_hide_epoch.wrapping_add(1);

        #[cfg(target_os = "macos")]
        if let Some(subview_id) = self.ios_native_subview_id
            && !self.ios_native_subview_hidden
        {
            log::debug!("hiding iOS simulator view (subview {subview_id})");
            self.ios_native_subview_hidden = true;
            window.set_native_subview_hidden(subview_id, true);
        }

        #[cfg(not(target_os = "macos"))]
        let _ = window;

        self.stop_ios_pasteboard_sync();
    }

    /// Hides the simulator whenever the dock hosting this panel is closed.
    ///
    /// The simulator is a native child window, so nothing about the dock's own layout takes
    /// it off screen: closing the dock would leave it floating over the workspace. Watching
    /// the dock covers every way it can close, including the ones that never deactivate the
    /// panel first.
    fn observe_devices_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.devices_only {
            return;
        }

        let Some(workspace) = self
            .multi_workspace
            .upgrade()
            .map(|multi_workspace| multi_workspace.read(cx).workspace().clone())
        else {
            return;
        };

        let dock = workspace
            .read(cx)
            .dock_at_position(DockPosition::Devices)
            .clone();
        if self.observed_devices_dock == Some(dock.entity_id()) {
            return;
        }

        // Only the transition to closed hides it: the dock re-notifies on every notify of this
        // panel, and in a scene the dock stays closed while the panel is shown in a pane, so
        // hiding on "is closed" fought the pane's render and froze the app re-adding the child
        // window and restarting the pasteboard sync on every frame.
        let mut was_open = dock.read(cx).is_open();
        self.devices_dock_subscription =
            Some(cx.observe_in(&dock, window, move |this, dock, window, cx| {
                let is_open = dock.read(cx).is_open();
                if was_open && !is_open {
                    this.hide_ios_simulator_view(window);
                }
                was_open = is_open;
            }));
        self.observed_devices_dock = Some(dock.entity_id());
    }

    fn remove_ios_simulator_view(&mut self, window: &mut Window) {
        #[cfg(target_os = "macos")]
        if let Some(subview_id) = self.ios_native_subview_id.take() {
            window.remove_native_subview(subview_id);
        }

        #[cfg(not(target_os = "macos"))]
        let _ = window;

        self.ios_native_subview_id = None;
        self.ios_native_subview_udid = None;
        self.ios_native_subview_hidden = false;
        self.ios_simulator_bounds = None;
    }

    fn shutdown_ios_simulator(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.remove_ios_simulator_view(window);
        self.stop_ios_pasteboard_sync();

        let udids: Vec<String> = self
            .ios_devices
            .iter()
            .map(|device| device.udid.clone())
            .collect();

        if !udids.is_empty() {
            cx.background_spawn(async move {
                for udid in udids {
                    let output = smol::process::Command::new("xcrun")
                        .args(["simctl", "shutdown", &udid])
                        .output()
                        .await;
                    if let Err(error) = output {
                        log::warn!("failed to shutdown iOS simulator {udid}: {error:#}");
                    }
                }
            })
            .detach();
        }

        self.ios_devices.clear();
        self.selected_ios_device_udid = None;
        self.ios_simulator_started = false;
        self.ios_simulator_error = None;
        self.ios_failed_device_udid = None;
        self.ios_device_discovery_task = None;
        cx.notify();
    }

    #[cfg(target_os = "macos")]
    fn sync_ios_simulator_view(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(udid) = self.selected_ios_device_udid.clone() else {
            self.remove_ios_simulator_view(window);
            self.stop_ios_pasteboard_sync();
            return;
        };

        // A device that is not booted has nothing to show or sync. Connecting to one still
        // booting yields a display that never produces frames (and the failure, remembered in
        // `ios_failed_device_udid`, would block the retry once the boot completes); syncing one
        // that stopped would restart the pasteboard polling on every frame.
        if !self.is_ios_device_booted(&udid) {
            return;
        }

        // Paste inside the simulator only works while the pasteboards are kept in step; the
        // sync follows the visible device, so start it here rather than on selection.
        self.sync_ios_pasteboard(window, cx);

        if self.ios_native_subview_udid.as_deref() == Some(udid.as_str()) {
            if let Some(subview_id) = self.ios_native_subview_id {
                if self.ios_native_subview_hidden {
                    log::debug!("showing iOS simulator view (subview {subview_id})");
                    self.ios_native_subview_hidden = false;
                    window.set_native_subview_hidden(subview_id, false);
                }
                if self.ios_simulator_bounds.as_ref() != Some(&bounds) {
                    window.resize_simulator_display_view(subview_id, bounds);
                    self.ios_simulator_bounds = Some(bounds);
                }
            }
            return;
        }

        if self.ios_failed_device_udid.as_deref() == Some(udid.as_str()) {
            return;
        }

        self.remove_ios_simulator_view(window);
        match window.create_simulator_display_view(&udid, bounds.size) {
            Ok(display_view) => match unsafe { window.add_native_subview(display_view, bounds) } {
                Some(subview_id) => {
                    log::debug!("mounted iOS simulator view (subview {subview_id})");
                    self.ios_native_subview_id = Some(subview_id);
                    self.ios_native_subview_udid = Some(udid);
                    self.ios_native_subview_hidden = false;
                    window.resize_simulator_display_view(subview_id, bounds);
                    self.ios_simulator_bounds = Some(bounds);
                    self.ios_simulator_error = None;
                    self.ios_failed_device_udid = None;
                }
                None => {
                    self.ios_simulator_error = Some(t!("sidebar.ios.mount_failed"));
                    self.ios_failed_device_udid = Some(udid);
                    cx.notify();
                }
            },
            Err(error) => {
                self.ios_simulator_error =
                    Some(t!("sidebar.ios.open_failed", error = format!("{error:#}")));
                self.ios_failed_device_udid = Some(udid);
                cx.notify();
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn render_ios_simulator(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.ios_simulator_manager.is_none() {
            cx.defer_in(window, |this, window, cx| {
                this.ensure_ios_simulator_manager(window, cx)
            });
        }
        let (xcode, job, last_error) = self
            .ios_simulator_manager
            .as_ref()
            .map(|manager| {
                let manager = manager.read(cx);
                (
                    manager.xcode().cloned(),
                    manager.prepare_job().cloned(),
                    manager.last_error().cloned(),
                )
            })
            .unwrap_or_default();
        if let Some(xcode) = xcode.filter(|xcode| !xcode.is_ready()) {
            return self.render_xcode_missing(&xcode, cx).into_any_element();
        }
        if !self.ios_simulator_started {
            return EmptyState::new(IconName::Smartphone, t!("sidebar.ios.title"))
                .description(t!("sidebar.ios.boot_prompt"))
                .action(
                    primary_button(
                        "boot-ios-simulator",
                        Some(IconName::PlayFilled),
                        t!("sidebar.ios.boot_button"),
                        None,
                        cx,
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.ios_simulator_started = true;
                        this.refresh_ios_devices(window, cx);
                        cx.notify();
                    })),
                )
                .into_any_element();
        }

        let is_discovering_devices = self.ios_device_discovery_task.is_some();
        let header = self.render_ios_device_selector(job.as_ref(), window, cx);
        if let Some(job) = job {
            // The simulator is a native child window above the panel; it has to step aside
            // while the job takes its place.
            if self.ios_native_subview_id.is_some() && !self.ios_native_subview_hidden {
                cx.defer_in(window, |this, window, _| {
                    this.hide_ios_simulator_view(window)
                });
            }
            return v_flex()
                .flex_1()
                .min_h_0()
                .child(header)
                .child(self.render_prepare_job(&job, DevicePlatform::Ios, cx))
                .into_any_element();
        }
        let busy_message = self.ios_busy_message.clone();
        let has_devices = !self.ios_devices.is_empty();
        let error = self.ios_simulator_error.clone().or(last_error);
        let selected_device = self.selected_ios_device_udid.clone();
        let sidebar = cx.weak_entity();
        let overlay = if let Some(error) = error {
            Some(
                EmptyState::new(IconName::Warning, t!("sidebar.ios.failed_title"))
                    .tone(EmptyStateTone::Error)
                    .detail(error)
                    .action(
                        h_flex()
                            .gap_2()
                            .child(render_open_log_button("open-log-ios", cx))
                            .child(
                                primary_button(
                                    "retry-ios-simulator",
                                    Some(IconName::RotateCw),
                                    t!("sidebar.devices.retry"),
                                    None,
                                    cx,
                                )
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        if let Some(manager) = this.ios_simulator_manager.clone() {
                                            manager.update(cx, |manager, cx| {
                                                manager.dismiss_error(cx)
                                            });
                                        }
                                        this.ios_simulator_error = None;
                                        this.refresh_ios_devices(window, cx);
                                        cx.notify();
                                    },
                                )),
                            ),
                    ),
            )
        } else if let Some(busy_message) = busy_message {
            Some(
                EmptyState::new(IconName::LoadCircle, busy_message)
                    .spinning(true)
                    .description(t!("sidebar.ios.first_boot_slow")),
            )
        } else if !is_discovering_devices && !has_devices {
            Some(
                EmptyState::new(IconName::Smartphone, t!("sidebar.ios.no_simulators"))
                    .description(t!("sidebar.ios.no_simulators_description")),
            )
        } else if has_devices && selected_device.is_none() {
            Some(EmptyState::new(
                IconName::Smartphone,
                t!("sidebar.ios.select_to_open"),
            ))
        } else {
            None
        };

        v_flex()
            .flex_1()
            .min_h_0()
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .cursor_default()
                    .child(v_flex().size_full().children(overlay))
                    .child(
                        canvas(
                            move |bounds, window, cx| {
                                // The sync runs after this frame, by which point the panel may
                                // already have been taken off screen — showing the native view
                                // then would leave it floating over the workspace.
                                let epoch = match sidebar.upgrade() {
                                    Some(sidebar) => sidebar.read(cx).ios_view_hide_epoch,
                                    None => return,
                                };
                                window.defer(cx, move |window, cx| {
                                    sidebar
                                        .update(cx, |this, cx| {
                                            if this.ios_view_hide_epoch != epoch {
                                                return;
                                            }
                                            this.sync_ios_simulator_view(bounds, window, cx);
                                        })
                                        .log_err();
                                });
                            },
                            |_, _, _, _| {},
                        )
                        // Without an explicit inset, an absolutely positioned
                        // element keeps its static position, which is below the
                        // full-height sibling above.
                        .absolute()
                        .inset_0()
                        .size_full(),
                    ),
            )
            .into_any_element()
    }

    /// Board A on iOS: the simulator picker with its status chips and the manager's actions.
    #[cfg(target_os = "macos")]
    fn render_ios_device_selector(
        &self,
        job: Option<&PrepareJob>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_discovering_devices = self.ios_device_discovery_task.is_some();
        let selected_udid = self.selected_ios_device_udid.clone();
        let managed_devices = self
            .ios_simulator_manager
            .as_ref()
            .map(|manager| manager.read(cx).devices().to_vec())
            .filter(|devices| !devices.is_empty());
        // Until the manager has listed them, the picker falls back to the panel's own list.
        let entries: Vec<(String, String, Option<String>, DeviceStatus)> = match managed_devices {
            Some(devices) => devices
                .iter()
                .map(|device| {
                    (
                        device.udid.clone(),
                        device.name.clone(),
                        ios_device_manager::device_os_label(device),
                        ios_device_manager::device_status(device),
                    )
                })
                .collect(),
            None => self
                .ios_devices
                .iter()
                .map(|device| {
                    (
                        device.udid.clone(),
                        device.name.clone(),
                        device.os_version.clone(),
                        device.status(),
                    )
                })
                .collect(),
        };
        let entries: Vec<_> = entries
            .into_iter()
            .map(|(udid, name, os, status)| {
                // A discovery pass boots the selected device when it is not up yet, so while one
                // runs a device that is not booted is on its way there.
                let status = if is_discovering_devices
                    && selected_udid.as_deref() == Some(udid.as_str())
                    && matches!(status, DeviceStatus::Shutdown)
                {
                    DeviceStatus::Booting
                } else {
                    status
                };
                (udid, name, os, status)
            })
            .collect();
        let selected_summary = match job.and_then(|job| job.device.clone()) {
            Some((name, os_version)) => Some(DevicePickerSummary {
                name,
                os_version: Some(os_version),
                status: Some(DeviceStatus::Preparing),
            }),
            None => selected_udid.as_ref().and_then(|udid| {
                entries
                    .iter()
                    .find(|(entry_udid, ..)| entry_udid == udid)
                    .map(|(_, name, os, status)| DevicePickerSummary {
                        name: name.clone().into(),
                        os_version: os.clone().map(SharedString::from),
                        status: Some(*status),
                    })
            }),
        };
        let has_entries = !entries.is_empty();
        let sidebar = cx.weak_entity();
        let menu_selection = selected_udid;
        let device_menu = ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
            menu = menu.header(t!("sidebar.ios.menu_header"));
            for (udid, name, os, status) in entries {
                let is_selected = menu_selection.as_deref() == Some(udid.as_str());
                let sidebar = sidebar.clone();
                menu = menu.custom_entry(
                    move |_window, cx| {
                        h_flex()
                            .w_full()
                            .min_w(px(300.))
                            .py_1()
                            .gap_2p5()
                            .child(div().w(px(14.)).flex_none().when(is_selected, |this| {
                                this.child(
                                    Icon::new(IconName::Check)
                                        .size(IconSize::Small)
                                        .color(Color::Accent),
                                )
                            }))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        Label::new(name.clone())
                                            .weight(FontWeight::SEMIBOLD)
                                            .truncate(),
                                    )
                                    .children(os.clone().map(|os| {
                                        Label::new(os).size(LabelSize::XSmall).color(Color::Muted)
                                    })),
                            )
                            .child(render_device_status_chip(status, cx))
                            .into_any_element()
                    },
                    move |window, cx| {
                        let udid = udid.clone();
                        sidebar
                            .update(cx, |this, cx| this.choose_ios_device(udid, window, cx))
                            .log_err();
                    },
                );
            }
            let action = |label: SharedString, icon: IconName, entry: Option<IosManagerEntry>| {
                let sidebar = sidebar.clone();
                ContextMenuEntry::new(label)
                    .icon(icon)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .handler(move |window, cx| {
                        sidebar
                            .update(cx, |this, cx| match entry {
                                Some(IosManagerEntry::Simulators) => this.show_ios_device_manager(
                                    IosManagerEntry::Simulators,
                                    window,
                                    cx,
                                ),
                                Some(IosManagerEntry::NewSimulator) => this
                                    .show_ios_device_manager(
                                        IosManagerEntry::NewSimulator,
                                        window,
                                        cx,
                                    ),
                                None => {
                                    this.refresh_ios_devices(window, cx);
                                    if let Some(manager) = this.ios_simulator_manager.clone() {
                                        manager.update(cx, |manager, cx| manager.refresh(cx));
                                    }
                                }
                            })
                            .log_err();
                    })
            };
            menu.separator()
                .item(action(
                    t!("sidebar.ios.new_simulator"),
                    IconName::Plus,
                    Some(IosManagerEntry::NewSimulator),
                ))
                .item(action(
                    t!("sidebar.ios.manage_simulators_ellipsis"),
                    IconName::Sliders,
                    Some(IosManagerEntry::Simulators),
                ))
                .item(action(
                    t!("sidebar.devices.refresh_list"),
                    IconName::RotateCw,
                    None,
                ))
        });

        HeaderBar::new("ios-device-header")
            .child(render_device_picker(
                "ios-simulator-selector",
                t!("sidebar.ios.title"),
                selected_summary,
                t!("sidebar.ios.select_placeholder"),
                device_menu,
                is_discovering_devices && !has_entries,
                cx,
            ))
            .end_child(
                IconButton::new("manage-ios-simulators", IconName::Sliders)
                    .icon_size(IconSize::Small)
                    .aria_label(t!("sidebar.ios.manage_simulators"))
                    .tooltip(Tooltip::text(t!("sidebar.ios.manage_simulators")))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.show_ios_device_manager(IosManagerEntry::Simulators, window, cx);
                    })),
            )
            .into_any_element()
    }

    /// Board J: what is missing before the iOS tab can manage simulators.
    #[cfg(target_os = "macos")]
    fn render_xcode_missing(&self, xcode: &XcodeStatus, cx: &mut Context<Self>) -> Div {
        let colors = cx.theme().colors().clone();
        let success = Color::Success.color(cx);
        let warning = Color::Warning.color(cx);
        let xcode_app = xcode.xcode_app.clone();
        let app_path = xcode_app
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "/Applications/Xcode.app".to_string());
        let select_command = format!("sudo xcode-select -s {app_path}");
        let selected = xcode.xcode_version.is_some();

        #[derive(Clone, Copy, PartialEq)]
        enum Mark {
            Done,
            Problem,
            Pending,
        }
        let steps: Vec<(Mark, SharedString, Option<SharedString>, Option<String>)> = vec![
            (
                if xcode.command_line_tools_found() {
                    Mark::Done
                } else {
                    Mark::Pending
                },
                t!("sidebar.xcode.command_line_tools_found"),
                None,
                None,
            ),
            match &xcode_app {
                Some(path) => (
                    Mark::Done,
                    t!("sidebar.xcode.found"),
                    Some(path.display().to_string().into()),
                    None,
                ),
                None => (
                    Mark::Problem,
                    t!("sidebar.xcode.not_found"),
                    Some(t!("sidebar.xcode.not_found_detail")),
                    None,
                ),
            },
            (
                if selected { Mark::Done } else { Mark::Pending },
                t!("sidebar.xcode.select_step"),
                (!selected).then(|| t!("sidebar.xcode.select_step_detail")),
                (!selected).then(|| select_command.clone()),
            ),
            (
                if xcode.license_accepted {
                    Mark::Done
                } else {
                    Mark::Pending
                },
                t!("sidebar.xcode.license_step"),
                (selected && !xcode.license_accepted)
                    .then(|| t!("sidebar.xcode.license_step_detail")),
                None,
            ),
            (Mark::Pending, t!("sidebar.xcode.runtime_step"), None, None),
        ];
        let rows = steps
            .into_iter()
            .enumerate()
            .map(|(index, (mark, label, detail, command))| {
                let marker = div()
                    .size(px(16.))
                    .mt_0p5()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .map(|this| match mark {
                        Mark::Done => this.bg(success.opacity(0.12)).child(
                            Icon::new(IconName::Check)
                                .size(IconSize::XSmall)
                                .color(Color::Success),
                        ),
                        Mark::Problem => this.bg(warning.opacity(0.12)).child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::XSmall)
                                .color(Color::Warning),
                        ),
                        Mark::Pending => this.border(px(1.5)).border_color(colors.border_selected),
                    });
                h_flex()
                    .w_full()
                    .gap_2p5()
                    .items_start()
                    .child(marker)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1p5()
                            .child(
                                Label::new(label)
                                    .size(LabelSize::Small)
                                    .weight(if command.is_some() {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .color(if mark == Mark::Pending && command.is_none() {
                                        Color::Placeholder
                                    } else {
                                        Color::Default
                                    }),
                            )
                            .children(detail.map(|detail| {
                                Label::new(detail)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted)
                            }))
                            .children(command.map(|command| {
                                let copied = command.clone();
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Label::new(command)
                                            .size(LabelSize::XSmall)
                                            .buffer_font(cx)
                                            .color(Color::Placeholder),
                                    )
                                    .child(
                                        IconButton::new(
                                            ("copy-xcode-command", index),
                                            IconName::Copy,
                                        )
                                        .icon_size(IconSize::XSmall)
                                        .tooltip(Tooltip::text(t!("sidebar.xcode.copy_command")))
                                        .on_click(
                                            move |_, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copied.clone(),
                                                ))
                                            },
                                        ),
                                    )
                            })),
                    )
            });
        let open_label = if xcode_app.is_some() {
            t!("sidebar.xcode.open_xcode")
        } else {
            t!("sidebar.xcode.open_app_store")
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .justify_center()
            .px_5()
            .py_6()
            .gap_5()
            .child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        Label::new(t!("sidebar.xcode.title"))
                            .size(LabelSize::Large)
                            .weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        Label::new(t!("sidebar.xcode.description"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap(px(14.))
                    .p_4()
                    .rounded_lg()
                    .bg(colors.elevated_surface_background)
                    .border_1()
                    .border_color(colors.border)
                    .children(rows),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(t!("sidebar.xcode.recheck_on_focus"))
                                .size(LabelSize::XSmall)
                                .color(Color::Placeholder),
                        ),
                    )
                    .child(
                        secondary_button(
                            "recheck-xcode",
                            None,
                            t!("sidebar.xcode.recheck"),
                            true,
                            cx,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(manager) = this.ios_simulator_manager.clone() {
                                manager.update(cx, |manager, cx| manager.refresh(cx));
                            }
                        })),
                    )
                    .child(
                        primary_button("open-xcode", None, open_label, None, cx).on_click(
                            move |_, _, cx| match &xcode_app {
                                Some(path) => cx.open_with_system(path),
                                None => cx.open_url("macappstore://apps.apple.com/app/id497799835"),
                            },
                        ),
                    ),
            )
    }

    #[cfg(not(target_os = "macos"))]
    fn render_ios_simulator(&self, _window: &mut Window, _cx: &mut Context<Self>) -> AnyElement {
        EmptyState::new(IconName::Smartphone, t!("sidebar.ios.embedded_macos_only"))
            .into_any_element()
    }

    fn ensure_android_sdk_manager(&mut self, cx: &mut Context<Self>) {
        if let Some(manager) = self.android_sdk_manager.as_ref() {
            manager.update(cx, |manager, cx| manager.refresh(cx));
            return;
        }
        let manager = cx.new(AndroidSdkManager::new);
        self._subscriptions
            .push(cx.observe(&manager, |_, _, cx| cx.notify()));
        self.android_sdk_manager = Some(manager);
    }

    fn with_android_sdk_manager(
        &mut self,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut AndroidSdkManager, &mut Context<AndroidSdkManager>),
    ) {
        if let Some(manager) = self.android_sdk_manager.clone() {
            manager.update(cx, update);
        }
    }

    /// Forwards a touch event to the emulator's low-latency gRPC input
    /// channel, returning false when it is unavailable and the caller should
    /// use the adb tap/swipe fallback instead.
    fn android_send_grpc_touch(&mut self, x: u32, y: u32, pressed: bool, cx: &mut App) -> bool {
        let Some(manager) = self.android_sdk_manager.clone() else {
            return false;
        };
        manager.update(cx, |manager, _| manager.send_touch(x, y, pressed))
    }

    /// Maps a window position to Android device-pixel coordinates, taking the
    /// aspect-fit letterboxing of the streamed screen into account. Returns
    /// `None` when the position is outside the displayed screen.
    fn android_device_point(&self, position: Point<Pixels>, cx: &App) -> Option<(u32, u32)> {
        let bounds = self.android_screen_bounds?;
        let manager = self.android_sdk_manager.as_ref()?;
        let (screen_width, screen_height) = manager.read(cx).screen_size()?;
        if screen_width == 0 || screen_height == 0 {
            return None;
        }

        let container_width = f32::from(bounds.size.width);
        let container_height = f32::from(bounds.size.height);
        let scale =
            (container_width / screen_width as f32).min(container_height / screen_height as f32);
        if scale <= 0. {
            return None;
        }
        let displayed_width = screen_width as f32 * scale;
        let displayed_height = screen_height as f32 * scale;
        let origin_x = f32::from(bounds.origin.x) + (container_width - displayed_width) / 2.;
        let origin_y = f32::from(bounds.origin.y) + (container_height - displayed_height) / 2.;

        let x = (f32::from(position.x) - origin_x) / scale;
        let y = (f32::from(position.y) - origin_y) / scale;
        if x < 0. || y < 0. || x >= screen_width as f32 || y >= screen_height as f32 {
            return None;
        }
        Some((x as u32, y as u32))
    }

    /// Retires Android screen frames from the window's sprite atlas once they
    /// are two renders old. Dropping a frame's texture any earlier races the
    /// Metal renderer, which panics if the last-painted scene still references
    /// the freed atlas texture (same pattern as `RemoteVideoTrackView`).
    fn track_android_rendered_frame(&mut self, window: &mut Window, cx: &App) {
        let latest_frame = self
            .android_sdk_manager
            .as_ref()
            .and_then(|manager| manager.read(cx).screen_frame().cloned());
        match latest_frame {
            Some(latest_frame) => {
                if self
                    .android_current_rendered_frame
                    .as_ref()
                    .is_some_and(|frame| frame.id == latest_frame.id)
                {
                    return;
                }
                if let Some(previous) = self.android_previous_rendered_frame.take()
                    && previous.id != latest_frame.id
                {
                    window.drop_image(previous).log_err();
                }
                self.android_previous_rendered_frame = self.android_current_rendered_frame.take();
                self.android_current_rendered_frame = Some(latest_frame);
            }
            None => {
                if let Some(previous) = self.android_previous_rendered_frame.take() {
                    window.drop_image(previous).log_err();
                }
                self.android_previous_rendered_frame = self.android_current_rendered_frame.take();
            }
        }
    }

    fn render_android_emulator_screen(&self, cx: &mut Context<Self>) -> Div {
        let (frame, screen_size) = self
            .android_sdk_manager
            .as_ref()
            .map(|manager| {
                let manager = manager.read(cx);
                (manager.screen_frame().cloned(), manager.screen_size())
            })
            .unwrap_or((None, None));

        v_flex().flex_1().min_h_0().child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                // The emulator screen is a plain image, so keystrokes only
                // reach it while this element holds focus.
                .track_focus(&self.android_screen_focus)
                .key_context("AndroidEmulatorScreen")
                // Bindings win over `on_key_down`, so clipboard shortcuts have to arrive as
                // actions; `emulator_key_for_keystroke` drops anything with Cmd held anyway.
                .on_action(cx.listener(|this, _: &PasteIntoDevice, _, cx| {
                    this.paste_into_android_device(cx);
                }))
                .on_action(cx.listener(|this, _: &CopyFromDevice, _, cx| {
                    this.copy_from_android_device(cx);
                }))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    let Some(key) = emulator_key_for_keystroke(&event.keystroke) else {
                        return;
                    };
                    this.with_android_sdk_manager(cx, |manager, cx| {
                        manager.send_key(key, cx);
                    });
                }))
                .map(|this| match frame {
                    Some(frame) if screen_size.is_some() => this
                        .child(
                            img(frame)
                                .object_fit(ObjectFit::Contain)
                                .size_full()
                                .absolute(),
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, window, cx| {
                                // Clicking the screen takes keyboard focus,
                                // matching how tapping a text field on a
                                // real device starts typing.
                                this.android_screen_focus.focus(window, cx);
                                let Some((x, y)) = this.android_device_point(event.position, cx)
                                else {
                                    return;
                                };
                                let via_grpc_touch = this.android_send_grpc_touch(x, y, true, cx);
                                this.android_pointer_down = Some(AndroidPointerDown {
                                    down_position: event.position,
                                    last_position: event.position,
                                    started_at: std::time::Instant::now(),
                                    via_grpc_touch,
                                });
                            }),
                        )
                        .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                            let Some(pointer) = &this.android_pointer_down else {
                                return;
                            };
                            if !pointer.via_grpc_touch {
                                return;
                            }
                            if event.pressed_button != Some(MouseButton::Left) {
                                // The button was released outside the
                                // screen area; end the touch at the last
                                // point we forwarded.
                                let last_position = pointer.last_position;
                                this.android_pointer_down = None;
                                if let Some((x, y)) = this.android_device_point(last_position, cx) {
                                    this.android_send_grpc_touch(x, y, false, cx);
                                }
                                return;
                            }
                            if let Some((x, y)) = this.android_device_point(event.position, cx) {
                                this.android_send_grpc_touch(x, y, true, cx);
                                if let Some(pointer) = &mut this.android_pointer_down {
                                    pointer.last_position = event.position;
                                }
                            }
                        }))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseUpEvent, _, cx| {
                                let Some(pointer) = this.android_pointer_down.take() else {
                                    return;
                                };
                                if pointer.via_grpc_touch {
                                    let position =
                                        this.android_device_point(event.position, cx).or_else(
                                            || this.android_device_point(pointer.last_position, cx),
                                        );
                                    if let Some((x, y)) = position {
                                        this.android_send_grpc_touch(x, y, false, cx);
                                    }
                                    return;
                                }
                                let Some(from) =
                                    this.android_device_point(pointer.down_position, cx)
                                else {
                                    return;
                                };
                                let Some(to) = this.android_device_point(event.position, cx) else {
                                    return;
                                };
                                let dragged_distance = (f32::from(
                                    event.position.x - pointer.down_position.x,
                                ))
                                .hypot(f32::from(event.position.y - pointer.down_position.y));
                                this.with_android_sdk_manager(cx, |manager, cx| {
                                    if dragged_distance < 4. {
                                        manager.send_tap(from.0, from.1, cx);
                                    } else {
                                        let duration = pointer.started_at.elapsed().clamp(
                                            Duration::from_millis(50),
                                            Duration::from_millis(800),
                                        );
                                        manager.send_swipe(from, to, duration, cx);
                                    }
                                });
                            }),
                        ),
                    _ => this.child(
                        v_flex()
                            .size_full()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::ArrowCircle)
                                    .size(IconSize::XLarge)
                                    .color(Color::Muted)
                                    .with_rotate_animation(2),
                            )
                            .child(Label::new(t!("sidebar.android.connecting_screen"))),
                    ),
                })
                .child(
                    canvas(
                        {
                            let sidebar = cx.weak_entity();
                            move |bounds, _, cx| {
                                sidebar
                                    .update(cx, |this, _| {
                                        this.android_screen_bounds = Some(bounds);
                                    })
                                    .log_err();
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .inset_0()
                    .size_full(),
                ),
        )
    }

    /// Toolbar with the virtual device picker, mirroring the iOS one. There
    /// is nothing to pick before the SDK is installed, since AVDs cannot
    /// exist yet.
    fn render_android_device_selector(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let manager = self.android_sdk_manager.clone()?;
        let (state, avds, selected_avd, running_avd, job_device) = {
            let manager = manager.read(cx);
            (
                manager.state().clone(),
                manager.avds().to_vec(),
                manager.selected_avd().map(str::to_string),
                manager.running_avd().map(str::to_string),
                manager.prepare_job().and_then(|job| job.device.clone()),
            )
        };
        if matches!(
            state,
            AndroidSdkState::Unknown
                | AndroidSdkState::NotInstalled
                | AndroidSdkState::Installing(_)
        ) {
            return None;
        }

        let has_avds = !avds.is_empty();
        let is_busy = matches!(state, AndroidSdkState::EmulatorBooting);
        let booting = matches!(state, AndroidSdkState::EmulatorBooting);
        let avd_status = |avd: &android_sdk::AndroidAvd| {
            if running_avd.as_deref() == Some(avd.name.as_str()) {
                if booting {
                    DeviceStatus::Booting
                } else {
                    DeviceStatus::Running
                }
            } else if avd.image_missing() {
                DeviceStatus::ImageMissing
            } else {
                DeviceStatus::Shutdown
            }
        };
        let selected_summary = match job_device {
            Some((name, os_version)) => Some(DevicePickerSummary {
                name,
                os_version: Some(os_version),
                status: Some(DeviceStatus::Preparing),
            }),
            None => selected_avd
                .as_ref()
                .and_then(|name| avds.iter().find(|avd| &avd.name == name))
                .map(|avd| DevicePickerSummary {
                    name: avd.label().into(),
                    os_version: avd.os_label().map(Into::into),
                    status: Some(avd_status(avd)),
                }),
        };

        let sidebar = cx.weak_entity();
        let menu_avds: Vec<(android_sdk::AndroidAvd, DeviceStatus)> = avds
            .iter()
            .map(|avd| (avd.clone(), avd_status(avd)))
            .collect();
        let menu_selection = selected_avd;
        let device_menu = ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
            menu = menu.header(t!("sidebar.android.menu_header"));
            for (avd, status) in menu_avds {
                let is_selected = menu_selection.as_deref() == Some(avd.name.as_str());
                let label = avd.label();
                let os_label = avd.os_label();
                let name = avd.name;
                let sidebar = sidebar.clone();
                menu = menu.custom_entry(
                    move |_window, cx| {
                        h_flex()
                            .w_full()
                            .min_w(px(300.))
                            .py_1()
                            .gap_2p5()
                            .child(div().w(px(14.)).flex_none().when(is_selected, |this| {
                                this.child(
                                    Icon::new(IconName::Check)
                                        .size(IconSize::Small)
                                        .color(Color::Accent),
                                )
                            }))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        Label::new(label.clone())
                                            .weight(FontWeight::SEMIBOLD)
                                            .truncate(),
                                    )
                                    .children(os_label.clone().map(|os_label| {
                                        Label::new(os_label)
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted)
                                    })),
                            )
                            .child(render_device_status_chip(status, cx))
                            .into_any_element()
                    },
                    move |_window, cx| {
                        let name = name.clone();
                        sidebar
                            .update(cx, |this, cx| this.choose_android_avd(name, cx))
                            .log_err();
                    },
                );
            }
            let action = |label: SharedString, icon: IconName, entry: Option<ManagerEntry>| {
                let sidebar = sidebar.clone();
                ContextMenuEntry::new(label)
                    .icon(icon)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .handler(move |window, cx| {
                        sidebar
                            .update(cx, |this, cx| match entry {
                                Some(ManagerEntry::Devices) => this.show_android_device_manager(
                                    ManagerEntry::Devices,
                                    window,
                                    cx,
                                ),
                                Some(ManagerEntry::NewDevice) => this.show_android_device_manager(
                                    ManagerEntry::NewDevice,
                                    window,
                                    cx,
                                ),
                                None => this.with_android_sdk_manager(cx, |manager, cx| {
                                    manager.refresh(cx);
                                    manager.refresh_inventory(cx);
                                }),
                            })
                            .log_err();
                    })
            };
            menu.separator()
                .item(action(
                    t!("sidebar.android.new_device"),
                    IconName::Plus,
                    Some(ManagerEntry::NewDevice),
                ))
                .item(action(
                    t!("sidebar.android.manage_devices_ellipsis"),
                    IconName::Sliders,
                    Some(ManagerEntry::Devices),
                ))
                .item(action(
                    t!("sidebar.devices.refresh_list"),
                    IconName::RotateCw,
                    None,
                ))
        });

        Some(
            HeaderBar::new("android-device-header")
                .child(render_device_picker(
                    "android-avd-selector",
                    t!("sidebar.android.title"),
                    selected_summary,
                    if has_avds {
                        t!("sidebar.android.select_placeholder")
                    } else {
                        t!("sidebar.android.no_virtual_device")
                    },
                    device_menu,
                    is_busy || !has_avds,
                    cx,
                ))
                .end_child(
                    IconButton::new("manage-android-devices", IconName::Sliders)
                        .icon_size(IconSize::Small)
                        .aria_label(t!("sidebar.android.manage_devices"))
                        .tooltip(Tooltip::text(t!("sidebar.android.manage_devices")))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.show_android_device_manager(ManagerEntry::Devices, window, cx);
                        })),
                )
                .into_any_element(),
        )
    }

    /// Picking a device whose system image is gone downloads the image instead of booting it.
    fn choose_android_avd(&mut self, name: String, cx: &mut Context<Self>) {
        self.with_android_sdk_manager(cx, |manager, cx| {
            let missing_image = manager
                .avd(&name)
                .filter(|avd| avd.image_missing())
                .and_then(|avd| avd.system_image.clone());
            manager.select_avd(name, cx);
            if let Some(image) = missing_image {
                manager.prepare(PrepareRequest::DownloadImage(image), cx);
            }
        });
    }

    fn ensure_ios_simulator_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ios_simulator_manager.is_some() {
            return;
        }
        let manager = cx.new(IosSimulatorManager::new);
        self.ios_simulator_subscriptions
            .push(cx.observe(&manager, |_, _, cx| cx.notify()));
        // The missing-Xcode screen promises to check again once the user comes back from
        // installing it.
        self.ios_simulator_subscriptions
            .push(cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active() {
                    return;
                }
                if let Some(manager) = this.ios_simulator_manager.clone()
                    && manager
                        .read(cx)
                        .xcode()
                        .is_some_and(|xcode| !xcode.is_ready())
                {
                    manager.update(cx, |manager, cx| manager.refresh(cx));
                }
            }));
        self.ios_simulator_subscriptions.push(cx.subscribe_in(
            &manager,
            window,
            |this, manager, event, window, cx| match event {
                IosSimulatorEvent::OpenDevice(udid) => {
                    this.open_device_for_agent(
                        device_toolkit::AgentDevice::Ios { udid: udid.clone() },
                        window,
                        cx,
                    );
                }
                IosSimulatorEvent::StopDevice(udid) => {
                    if this.selected_ios_device_udid.as_deref() == Some(udid.as_str()) {
                        this.shutdown_ios_simulator(window, cx);
                    } else {
                        manager
                            .update(cx, |manager, cx| manager.shutdown_device(udid.clone(), cx))
                            .detach_and_log_err(cx);
                    }
                }
                IosSimulatorEvent::DevicesChanged => {
                    if this.ios_simulator_started {
                        this.refresh_ios_devices(window, cx);
                    }
                }
            },
        ));
        self.ios_simulator_manager = Some(manager);
    }

    fn show_ios_device_manager(
        &mut self,
        entry: IosManagerEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let Some(manager) = self.ios_simulator_manager.clone() else {
            return;
        };
        let weak_workspace = workspace.downgrade();
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, move |window, cx| {
                IosDeviceManagerModal::new(manager, weak_workspace, entry, window, cx)
            });
        });
    }

    /// Picking a simulator whose runtime is gone downloads the runtime instead of booting it,
    /// or opens the manager when Apple no longer offers that version.
    fn choose_ios_device(&mut self, udid: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(manager) = self.ios_simulator_manager.clone() else {
            self.select_ios_device(udid, window, cx);
            return;
        };
        let missing_version = manager
            .read(cx)
            .device(&udid)
            .filter(|device| !device.is_available)
            .and_then(|device| device.runtime_version());
        let Some(version) = missing_version else {
            self.select_ios_device(udid, window, cx);
            return;
        };
        let runtime = manager.read(cx).catalog().and_then(|catalog| {
            catalog
                .runtimes
                .iter()
                .find(|runtime| {
                    !runtime.prerelease
                        && ios_simulator::compare_versions(&runtime.version, &version)
                            == std::cmp::Ordering::Equal
                })
                .cloned()
        });
        match runtime {
            Some(runtime) => manager.update(cx, |manager, cx| {
                manager.prepare(
                    ios_simulator::PrepareRequest::DownloadRuntime {
                        version: runtime.version,
                        build: runtime.build,
                    },
                    cx,
                )
            }),
            None => self.show_ios_device_manager(IosManagerEntry::Simulators, window, cx),
        }
    }

    fn show_android_device_manager(
        &mut self,
        entry: ManagerEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let Some(manager) = self.android_sdk_manager.clone() else {
            return;
        };
        let weak_workspace = workspace.downgrade();
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, move |window, cx| {
                AndroidDeviceManagerModal::new(manager, weak_workspace, entry, window, cx)
            });
        });
    }

    /// Board F: the steps of a download or device change, with the download's progress. Both
    /// platforms share it; only cancelling differs.
    fn render_prepare_job(
        &self,
        job: &PrepareJob,
        platform: DevicePlatform,
        cx: &mut Context<Self>,
    ) -> Div {
        let first_boot = job
            .steps
            .get(job.current)
            .is_some_and(|step| step.kind == android_sdk::PrepareStepKind::FirstBoot);
        let steps = job
            .steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let running = index == job.current;
                let note = if running {
                    (step.kind == android_sdk::PrepareStepKind::Download)
                        .then(|| job.package.clone())
                        .flatten()
                        .map(|package| {
                            Label::new(package)
                                .size(LabelSize::XSmall)
                                .buffer_font(cx)
                                .color(Color::Placeholder)
                        })
                } else {
                    step.detail.clone().map(|detail| {
                        Label::new(detail)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                    })
                };
                render_prepare_step(
                    step.label.clone(),
                    index < job.current,
                    running,
                    running.then_some(job.progress).flatten(),
                    note,
                    cx,
                )
            })
            .collect::<Vec<_>>();
        let cancel = secondary_button(
            "cancel-android-prepare",
            None,
            t!("sidebar.prepare.cancel"),
            true,
            cx,
        )
        .on_click(cx.listener(move |this, _, _, cx| match platform {
            DevicePlatform::Android => this.with_android_sdk_manager(cx, |manager, cx| {
                if first_boot {
                    manager.stop_emulator(cx);
                } else {
                    manager.cancel_prepare(cx);
                }
            }),
            DevicePlatform::Ios => {
                if let Some(manager) = this.ios_simulator_manager.clone() {
                    manager.update(cx, |manager, cx| manager.cancel_prepare(cx));
                }
            }
        }));
        render_prepare_layout(
            job.title.clone(),
            job.description.clone(),
            steps,
            if first_boot {
                t!("sidebar.prepare.first_boot_slow")
            } else {
                t!("sidebar.prepare.can_close_dock")
            },
            Some(cancel.into_any_element()),
            cx,
        )
    }

    fn render_android_devices(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let selector = self.render_android_device_selector(window, cx);
        let content = self.render_android_devices_content(cx);
        match selector {
            Some(selector) => v_flex()
                .flex_1()
                .min_h_0()
                .child(selector)
                .child(content)
                .into_any_element(),
            None => content,
        }
    }

    fn render_android_devices_content(&self, cx: &mut Context<Self>) -> AnyElement {
        let (state, first_boot_job, selected_device) = self
            .android_sdk_manager
            .as_ref()
            .map(|manager| {
                let manager = manager.read(cx);
                let selected_device = manager
                    .selected_avd()
                    .and_then(|name| manager.avd(name))
                    .map(|avd| avd.label());
                (
                    manager.state().clone(),
                    manager.prepare_job().cloned(),
                    selected_device,
                )
            })
            .unwrap_or((AndroidSdkState::Unknown, None, None));

        match state {
            AndroidSdkState::Unknown => {
                EmptyState::new(IconName::LoadCircle, t!("sidebar.android.checking_sdk"))
                    .spinning(true)
                    .into_any_element()
            }
            AndroidSdkState::NotInstalled => {
                EmptyState::new(IconName::Smartphone, t!("sidebar.android.not_installed"))
                    .description(t!("sidebar.android.not_installed_description"))
                    .action(
                        primary_button(
                            "install-android-sdk",
                            Some(IconName::Download),
                            t!("sidebar.android.install_sdk"),
                            None,
                            cx,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.with_android_sdk_manager(cx, |manager, cx| manager.install(cx));
                        })),
                    )
                    .action(
                        Label::new(t!("sidebar.android.not_installed_hint"))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .into_any_element()
            }
            AndroidSdkState::Installing(step) => {
                let progress =
                    step.progress
                        .map(|(downloaded, total)| android_sdk::DownloadProgress {
                            downloaded,
                            total,
                            remaining: None,
                            installing: false,
                        });
                render_prepare_layout(
                    t!("sidebar.android.installing_title"),
                    None,
                    [render_prepare_step(
                        step.label, false, true, progress, None, cx,
                    )],
                    t!("sidebar.android.not_installed_hint"),
                    None,
                    cx,
                )
                .into_any_element()
            }
            AndroidSdkState::Installed => {
                EmptyState::new(IconName::Smartphone, t!("sidebar.android.create_avd_title"))
                    .description(t!("sidebar.android.sdk_installed_description"))
                    .action(
                        primary_button(
                            "create-android-avd",
                            Some(IconName::Plus),
                            t!("sidebar.android.create_avd"),
                            None,
                            cx,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.show_android_device_manager(ManagerEntry::NewDevice, window, cx);
                        })),
                    )
                    .into_any_element()
            }
            AndroidSdkState::AvdReady => EmptyState::new(
                IconName::Smartphone,
                match &selected_device {
                    Some(name) => t!("sidebar.android.device_off", name = name),
                    None => t!("sidebar.android.title"),
                },
            )
            .description(t!("sidebar.android.device_off_description"))
            .action(
                primary_button(
                    "boot-android-emulator",
                    Some(IconName::PlayFilled),
                    t!("sidebar.android.boot_emulator"),
                    None,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.with_android_sdk_manager(cx, |manager, cx| manager.boot_emulator(cx));
                })),
            )
            .action(
                Button::new(
                    "manage-android-devices-empty",
                    t!("sidebar.android.manage_devices"),
                )
                .style(ButtonStyle::Subtle)
                .start_icon(
                    Icon::new(IconName::Sliders)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.show_android_device_manager(ManagerEntry::Devices, window, cx);
                })),
            )
            .into_any_element(),
            AndroidSdkState::Preparing(job) => self
                .render_prepare_job(&job, DevicePlatform::Android, cx)
                .into_any_element(),
            AndroidSdkState::EmulatorBooting if first_boot_job.is_some() => match &first_boot_job {
                Some(job) => self
                    .render_prepare_job(job, DevicePlatform::Android, cx)
                    .into_any_element(),
                None => div().into_any_element(),
            },
            AndroidSdkState::EmulatorBooting => EmptyState::new(
                IconName::LoadCircle,
                match &selected_device {
                    Some(name) => t!("sidebar.android.booting_device", name = name),
                    None => t!("sidebar.android.booting"),
                },
            )
            .spinning(true)
            .description(t!("sidebar.android.booting_description"))
            .action(
                secondary_button(
                    "cancel-android-boot",
                    None,
                    t!("sidebar.prepare.cancel"),
                    true,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.with_android_sdk_manager(cx, |manager, cx| manager.stop_emulator(cx));
                })),
            )
            .into_any_element(),
            AndroidSdkState::EmulatorRunning { .. } => {
                self.render_android_emulator_screen(cx).into_any_element()
            }
            AndroidSdkState::Failed(message) => {
                EmptyState::new(IconName::Warning, t!("sidebar.android.failed_title"))
                    .tone(EmptyStateTone::Error)
                    .description(t!("sidebar.android.failed_description"))
                    .detail(message)
                    .action(
                        h_flex()
                            .gap_2()
                            .child(render_open_log_button("open-log-android", cx))
                            .child(
                                primary_button(
                                    "retry-android-sdk",
                                    Some(IconName::RotateCw),
                                    t!("sidebar.devices.retry"),
                                    None,
                                    cx,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.with_android_sdk_manager(cx, |manager, cx| {
                                            // Failed also covers install and device-creation errors,
                                            // where there is no device to boot again.
                                            let can_boot = manager
                                                .selected_avd()
                                                .is_some_and(|name| manager.avd(name).is_some());
                                            if can_boot {
                                                manager.boot_emulator(cx);
                                            } else {
                                                manager.refresh(cx);
                                            }
                                        });
                                    },
                                )),
                            ),
                    )
                    .into_any_element()
            }
        }
    }

    fn device_instance_kind(&self) -> DeviceInstanceKind {
        match self.device_platform {
            DevicePlatform::Android => DeviceInstanceKind::Android,
            DevicePlatform::Ios => DeviceInstanceKind::Ios,
        }
    }

    fn show_device_instance_kind(
        &mut self,
        kind: DeviceInstanceKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let kind = if DeviceInstanceKind::ALL.contains(&kind) {
            kind
        } else {
            DeviceInstanceKind::Android
        };
        match kind {
            DeviceInstanceKind::Android => {
                self.hide_ios_simulator_view(window);
                self.device_platform = DevicePlatform::Android;
                self.ensure_android_sdk_manager(cx);
            }
            DeviceInstanceKind::Ios => {
                self.device_platform = DevicePlatform::Ios;
                if self.ios_simulator_started {
                    self.refresh_ios_devices(window, cx);
                }
            }
        }
        cx.notify();
    }

    fn visible_device_tabs(&self) -> Vec<DeviceInstanceKind> {
        DeviceInstanceKind::ALL
            .iter()
            .copied()
            .filter(|kind| !self.hidden_device_tabs.contains(kind))
            .collect()
    }

    fn remove_device_tab(
        &mut self,
        kind: DeviceInstanceKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.hidden_device_tabs.contains(&kind) || self.visible_device_tabs().len() <= 1 {
            return;
        }
        self.hidden_device_tabs.push(kind);
        if self.device_instance_kind() == kind
            && let Some(next) = self.visible_device_tabs().first().copied()
        {
            self.show_device_instance_kind(next, window, cx);
        }
        self.serialize(cx);
        cx.notify();
    }

    fn add_device_tab(
        &mut self,
        kind: DeviceInstanceKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hidden_device_tabs.retain(|hidden| *hidden != kind);
        self.show_device_instance_kind(kind, window, cx);
        self.serialize(cx);
    }

    fn notify_device_instance_host(&self, cx: &mut Context<Self>) {
        cx.notify();
        if let Some(host) = &self.device_instance_host {
            host.update(cx, |_host, cx| cx.notify()).ok();
        }
    }

    fn visible_device_instance_count(&self) -> usize {
        usize::from(!self.own_device_instance_closed) + self.device_instances.len()
    }

    /// The kinds shown by every open instance, in the order they sit in the panel.
    fn open_device_instance_kinds(&self, cx: &App) -> Vec<DeviceInstanceKind> {
        (!self.own_device_instance_closed)
            .then(|| self.device_instance_kind())
            .into_iter()
            .chain(
                self.device_instances
                    .iter()
                    .map(|instance| instance.read(cx).device_instance_kind()),
            )
            .collect()
    }

    fn sync_device_instance_split(&mut self, cx: &mut Context<Self>) {
        let split = self.visible_device_instance_count() > 1;
        self.device_instance_split = split;
        for instance in &self.device_instances {
            instance.update(cx, |instance, cx| {
                instance.device_instance_split = split;
                cx.notify();
            });
        }
        cx.notify();
    }

    /// Asks the panel to open an instance after this one. Opening and closing touch every
    /// instance, including the one asking, so the panel acts once no instance is being
    /// updated.
    fn request_new_device_instance(
        &mut self,
        kind: DeviceInstanceKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let requester = cx.entity_id();
        let Some(host) = self.device_instance_host_entity(cx) else {
            return;
        };
        window.defer(cx, move |window, cx| {
            host.update(cx, |host, cx| {
                host.open_device_instance(requester, kind, window, cx);
            });
        });
    }

    fn request_close_device_instance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let requester = cx.entity_id();
        let Some(host) = self.device_instance_host_entity(cx) else {
            return;
        };
        window.defer(cx, move |window, cx| {
            host.update(cx, |host, cx| {
                host.close_device_instance(requester, window, cx);
            });
        });
    }

    fn device_instance_host_entity(&self, cx: &Context<Self>) -> Option<Entity<Sidebar>> {
        match &self.device_instance_host {
            Some(host) => host.upgrade(),
            None => Some(cx.entity()),
        }
    }

    /// Opens a new instance right after `after`, which is either this panel's own instance
    /// or one of `device_instances`.
    fn open_device_instance(
        &mut self,
        after: EntityId,
        kind: DeviceInstanceKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let ios_already_open = self
            .open_device_instance_kinds(cx)
            .contains(&DeviceInstanceKind::Ios);
        let host = cx.weak_entity();
        let instance = cx.new(|cx| Sidebar::new_device_instance(multi_workspace, host, window, cx));
        instance.update(cx, |instance, cx| {
            // Picking iOS from the menu asks to see a simulator, so it boots right away like
            // the start button would. With another iOS instance open that would land on the
            // same default device, so the choice is left to the start screen instead.
            if kind == DeviceInstanceKind::Ios && !ios_already_open {
                instance.ios_simulator_started = true;
            }
            instance.show_device_instance_kind(kind, window, cx);
        });

        let index = self
            .device_instances
            .iter()
            .position(|instance| instance.entity_id() == after)
            .map_or(0, |index| index + 1);
        let previous_count = self.visible_device_instance_count();
        self.device_instances.insert(index, instance.clone());
        self.sync_device_instance_split(cx);
        self.resize_devices_dock_for_instances(previous_count, window, cx);
        instance.read(cx).focus_handle.clone().focus(window, cx);
    }

    fn close_device_instance(
        &mut self,
        instance_id: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous_count = self.visible_device_instance_count();
        // The last instance stays: the panel itself closes through the dock.
        if previous_count < 2 {
            return;
        }

        if instance_id == cx.entity_id() {
            if self.own_device_instance_closed {
                return;
            }
            self.tear_down_device_instance(window, cx);
            self.own_device_instance_closed = true;
        } else {
            let Some(index) = self
                .device_instances
                .iter()
                .position(|instance| instance.entity_id() == instance_id)
            else {
                return;
            };
            let instance = self.device_instances.remove(index);
            instance.update(cx, |instance, cx| {
                instance.tear_down_device_instance(window, cx);
            });
        }

        self.sync_device_instance_split(cx);
        self.resize_devices_dock_for_instances(previous_count, window, cx);
    }

    /// Releases everything a closed instance shows. The simulator's native view would otherwise
    /// stay on screen, since it isn't drawn by the element tree.
    fn tear_down_device_instance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.remove_ios_simulator_view(window);
        self.stop_ios_pasteboard_sync();
        // Otherwise reopening the panel would boot a simulator for an instance nobody sees.
        self.ios_simulator_started = false;
        self.ios_device_discovery_task = None;
        self.ios_busy_message = None;
        self.android_sdk_manager = None;
        self.android_screen_bounds = None;
        self.android_pointer_down = None;

        // The last drawn scene may still reference these frames and be repainted before the
        // next one is built, so they leave the sprite atlas only once two newer frames exist.
        let retired_frames: Vec<_> = [
            self.android_current_rendered_frame.take(),
            self.android_previous_rendered_frame.take(),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !retired_frames.is_empty() {
            window.on_next_frame(move |window, _cx| {
                window.on_next_frame(move |window, _cx| {
                    for frame in retired_frames {
                        window.drop_image(frame).log_err();
                    }
                });
            });
        }
        cx.notify();
    }

    /// Keeps each instance as wide as it was: the dock grows by one instance when one opens
    /// and shrinks by one when one closes.
    fn resize_devices_dock_for_instances(
        &self,
        previous_count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next_count = self.visible_device_instance_count();
        if previous_count == 0 || previous_count == next_count {
            return;
        }
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let fallback_width = self.width * previous_count as f32;
        // Resizing the dock reads this panel, which is still being updated here.
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                let current_width = workspace
                    .dock_at_position(DockPosition::Devices)
                    .read(cx)
                    .stored_active_panel_size(window, cx)
                    .unwrap_or(fallback_width);
                let instance_width = current_width / previous_count as f32;
                workspace.resize_dock(
                    DockPosition::Devices,
                    instance_width * next_count as f32,
                    window,
                    cx,
                );
            });
        });
    }

    /// Whether keyboard focus is inside this instance. The panel's own instance contains the
    /// others in the focus tree, so focus inside one of them does not count for it.
    fn device_instance_focused(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.contains_focused(window, cx)
            && !self
                .device_instances
                .iter()
                .any(|instance| instance.read(cx).focus_handle.contains_focused(window, cx))
    }

    fn render_add_device_instance_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.weak_entity();
        let host = self
            .device_instance_host
            .clone()
            .unwrap_or_else(|| cx.weak_entity());

        PopoverMenu::new("add-device-instance-menu")
            .menu(move |window, cx| {
                let this = this.clone();
                // Read when the menu opens rather than while rendering: the host reads every
                // instance, including the one that would be mid-render.
                let open_kinds = host
                    .read_with(cx, |host, cx| host.open_device_instance_kinds(cx))
                    .unwrap_or_default();
                let hidden_tabs = this
                    .read_with(cx, |this, _| this.hidden_device_tabs.clone())
                    .unwrap_or_default();
                // A removed tab is the likelier intent, so it wins the preselection.
                let suggested = if hidden_tabs.is_empty() {
                    DeviceInstanceKind::ALL
                        .iter()
                        .position(|kind| !open_kinds.contains(kind))
                        .unwrap_or(0)
                } else {
                    0
                };
                let menu = ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
                    if !hidden_tabs.is_empty() {
                        menu = menu.header(t!("sidebar.device_instances.add_to_dock"));
                        for kind in hidden_tabs.iter().copied() {
                            let this = this.clone();
                            menu = menu.custom_entry(
                                move |_window, cx| {
                                    instance_menu_entry(
                                        kind,
                                        t!("sidebar.device_instances.restore_tab"),
                                        false,
                                        cx,
                                    )
                                },
                                move |window, cx| {
                                    this.update(cx, |this, cx| {
                                        this.add_device_tab(kind, window, cx);
                                    })
                                    .log_err();
                                },
                            );
                        }
                        menu = menu.separator();
                    }
                    menu = menu.header(t!("sidebar.device_instances.new_instance"));
                    for kind in DeviceInstanceKind::ALL.iter().copied() {
                        let already_open = open_kinds.contains(&kind);
                        let description = if already_open {
                            t!("sidebar.device_instances.already_open")
                        } else {
                            match kind {
                                DeviceInstanceKind::Android => {
                                    t!("sidebar.device_instances.android_emulator")
                                }
                                DeviceInstanceKind::Ios => t!("sidebar.ios.title"),
                            }
                        };
                        let this = this.clone();
                        menu = menu.custom_entry(
                            move |_window, cx| {
                                instance_menu_entry(kind, description.clone(), already_open, cx)
                            },
                            move |window, cx| {
                                this.update(cx, |this, cx| {
                                    this.request_new_device_instance(kind, window, cx);
                                })
                                .log_err();
                            },
                        );
                    }
                    menu
                });
                // The platform that is not open yet comes preselected, so + and enter open
                // the missing half of an iOS and Android pair.
                menu.update(cx, |menu, cx| {
                    menu.select_first(&SelectFirst, window, cx);
                    for _ in 0..suggested {
                        menu.select_next(&SelectNext, window, cx);
                    }
                });
                Some(menu)
            })
            .trigger_with_tooltip(
                IconButton::new("add-device-instance", IconName::Plus)
                    .icon_size(IconSize::Small)
                    .height(DEVICE_TOOL_SIZE.into())
                    .width(DEVICE_TOOL_SIZE)
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent)),
                Tooltip::text(t!("sidebar.device_instances.new_instance")),
            )
            .anchor(gpui::Anchor::TopRight)
            .with_handle(self.add_device_instance_menu_handle.clone())
    }

    fn render_devices_view(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_android = self.device_platform == DevicePlatform::Android;
        let current_kind = self.device_instance_kind();
        let visible_tabs = self.visible_device_tabs();
        let removable = visible_tabs.len() > 1;

        let colors = cx.theme().colors().clone();
        let hovered = self.hovered_device_tab;
        let tabs = visible_tabs.into_iter().map(|kind| {
            let selected = kind == current_kind;
            let show_remove = removable && hovered == Some(kind);
            let (tab_id, remove_id) = match kind {
                DeviceInstanceKind::Android => ("device-tab-android", "remove-device-tab-android"),
                DeviceInstanceKind::Ios => ("device-tab-ios", "remove-device-tab-ios"),
            };
            // Drawn here rather than with `ui::Tab`, whose slot keeps the remove button's
            // width even while it is hidden; the remove button should only take room under the
            // pointer.
            h_flex()
                .id(tab_id)
                .h(DEVICE_TOOL_SIZE)
                .pl(px(12.))
                .pr(if show_remove { px(8.) } else { px(12.) })
                .gap(px(6.))
                .rounded(px(6.))
                .cursor_pointer()
                .map(|this| {
                    if selected {
                        this.bg(colors.element_selected)
                    } else {
                        this.hover(|style| style.bg(colors.element_hover))
                    }
                })
                .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                    let next = if *hovering {
                        Some(kind)
                    } else if this.hovered_device_tab == Some(kind) {
                        None
                    } else {
                        this.hovered_device_tab
                    };
                    if next != this.hovered_device_tab {
                        this.hovered_device_tab = next;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.show_device_instance_kind(kind, window, cx);
                }))
                .child(
                    Icon::new(kind.icon())
                        .size(IconSize::XSmall)
                        .color(if selected {
                            Color::Accent
                        } else {
                            Color::Muted
                        }),
                )
                .child(
                    Label::new(kind.label())
                        .size(LabelSize::Small)
                        .weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .color(if selected {
                            Color::Default
                        } else {
                            Color::Muted
                        }),
                )
                .when(show_remove, |this| {
                    this.child(
                        IconButton::new(remove_id, IconName::Close)
                            .icon_size(IconSize::Indicator)
                            .height(px(16.).into())
                            .width(px(16.))
                            .tooltip(Tooltip::text(t!("sidebar.device_instances.remove_tab")))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.hovered_device_tab = None;
                                this.remove_device_tab(kind, window, cx);
                            })),
                    )
                })
        });

        let header_button = |button: IconButton| {
            button
                .icon_size(IconSize::Small)
                .height(DEVICE_TOOL_SIZE.into())
                .width(DEVICE_TOOL_SIZE)
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(
                h_flex()
                    .w_full()
                    .h(px(46.))
                    .flex_none()
                    .px_2()
                    .gap_1()
                    .child(
                        h_flex()
                            .p(px(3.))
                            .gap(px(2.))
                            .rounded(px(8.))
                            .bg(colors.elevated_surface_background)
                            .border_1()
                            .border_color(colors.border)
                            .children(tabs),
                    )
                    .child(div().flex_1())
                    .child(self.render_add_device_instance_button(cx))
                    .when(self.device_instance_split, |this| {
                        this.child(header_button(
                            IconButton::new("close-device-instance", IconName::Close)
                                .tooltip(Tooltip::text(t!(
                                    "sidebar.device_instances.close_instance"
                                )))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.request_close_device_instance(window, cx);
                                })),
                        ))
                    }),
            )
            .child(v_flex().flex_1().min_h_0().map(|this| {
                if is_android {
                    this.child(self.render_android_devices(window, cx))
                } else {
                    this.child(self.render_ios_simulator(window, cx))
                }
            }))
    }

    /// Runs one of the project's Expo commands in a task terminal. The command is the project's
    /// own package.json script, run with the package manager its lockfile names, so the device
    /// toolbar does what `yarn start` / `npm run ios` would; `npx expo` covers projects without one.
    fn spawn_expo_task(
        &mut self,
        workspace: &Entity<Workspace>,
        platform: DevicePlatform,
        script: ExpoScript,
        label: SharedString,
        device_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = workspace.read(cx).project().clone();
        if !project.read(cx).is_local() {
            self.report_device_task_error(
                workspace,
                platform,
                t!("sidebar.ios.requires_local_project"),
                cx,
            );
            return;
        }
        let Some(project_directory) = project
            .read(cx)
            .active_project_directory(cx)
            .map(|path| path.to_path_buf())
        else {
            self.report_device_task_error(
                workspace,
                platform,
                t!("sidebar.devices.no_project_directory"),
                cx,
            );
            return;
        };
        let fs = project.read(cx).fs().clone();
        let workspace = workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let (command, arguments) =
                resolve_expo_command(fs, &project_directory, platform, script, device_id).await;
            let command_label = std::iter::once(command.as_str())
                .chain(arguments.iter().map(String::as_str))
                .join(" ");
            let platform_key = match platform {
                DevicePlatform::Ios => "ios",
                DevicePlatform::Android => "android",
            };
            let script_key = match script {
                ExpoScript::Start => "start",
                ExpoScript::Run => "build",
            };
            let task = SpawnInTerminal {
                id: TaskId(format!(
                    "{platform_key}-{script_key}-{}",
                    project_directory.display()
                )),
                full_label: label.to_string(),
                label: label.to_string(),
                command: Some(command),
                args: arguments,
                command_label,
                cwd: Some(project_directory),
                env: HashMap::default(),
                use_new_terminal: true,
                allow_concurrent_runs: false,
                reveal: RevealStrategy::Always,
                reveal_target: RevealTarget::Dock,
                hide: HideStrategy::Never,
                shell: Shell::System,
                show_summary: true,
                show_command: true,
                show_rerun: true,
                save: SaveStrategy::None,
            };
            let run = workspace.update_in(cx, |workspace, window, cx| {
                workspace.spawn_in_terminal(task, window, cx)
            })?;
            this.update(cx, |this, cx| {
                if platform == DevicePlatform::Ios {
                    this.ios_simulator_error = None;
                }
                cx.notify();
            })?;
            // Resolves when the task ends; only a failure to start is worth reporting here,
            // the terminal shows the command's own exit.
            if let Some(Err(error)) = run.await {
                this.update(cx, |this, cx| {
                    this.report_device_task_error(
                        &workspace,
                        platform,
                        SharedString::from(error.to_string()),
                        cx,
                    );
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn report_device_task_error(
        &mut self,
        workspace: &Entity<Workspace>,
        platform: DevicePlatform,
        message: SharedString,
        cx: &mut Context<Self>,
    ) {
        match platform {
            DevicePlatform::Ios => {
                self.ios_simulator_error = Some(message);
                cx.notify();
            }
            DevicePlatform::Android => {
                struct AndroidDeviceTaskError;
                workspace.update(cx, |workspace, cx| {
                    workspace.show_toast(
                        Toast::new(
                            NotificationId::unique::<AndroidDeviceTaskError>(),
                            message.to_string(),
                        ),
                        cx,
                    );
                });
            }
        }
    }

    fn build_expo_ios(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(udid) = self.selected_ios_device_udid.clone() else {
            self.ios_simulator_error = Some(t!("sidebar.ios.select_booted_simulator"));
            cx.notify();
            return;
        };
        self.spawn_expo_task(
            workspace,
            DevicePlatform::Ios,
            ExpoScript::Run,
            t!("sidebar.tasks.build_ios"),
            Some(udid),
            window,
            cx,
        );
    }

    fn start_expo_ios(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_ios_device_udid.is_none() {
            self.ios_simulator_error = Some(t!("sidebar.ios.select_booted_simulator"));
            cx.notify();
            return;
        }
        self.spawn_expo_task(
            workspace,
            DevicePlatform::Ios,
            ExpoScript::Start,
            t!("sidebar.tasks.start_expo_ios"),
            None,
            window,
            cx,
        );

        // The installed app only connects once Metro answers; opening it earlier shows the
        // "could not connect to development server" screen.
        let workspace = workspace.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let ready = wait_for_port(executor, METRO_PORT, METRO_READY_TIMEOUT).await;
            this.update_in(cx, |this, window, cx| {
                if ready {
                    this.launch_installed_expo_ios(&workspace, window, cx);
                } else {
                    this.ios_simulator_error =
                        Some(t!("sidebar.devices.metro_not_ready", port = METRO_PORT));
                    cx.notify();
                }
            })
        })
        .detach_and_log_err(cx);
    }

    fn build_expo_android(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.spawn_expo_task(
            workspace,
            DevicePlatform::Android,
            ExpoScript::Run,
            t!("sidebar.tasks.build_android"),
            None,
            window,
            cx,
        );
    }

    fn start_expo_android(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.spawn_expo_task(
            workspace,
            DevicePlatform::Android,
            ExpoScript::Start,
            t!("sidebar.tasks.start_expo_android"),
            None,
            window,
            cx,
        );
    }

    /// Mirrors the host pasteboard into the selected simulator and back, so copy and paste
    /// inside iOS use the device's own gestures and shortcuts.
    ///
    /// The simulator display is a native child window that takes the keyboard for itself, so
    /// there is no keystroke for GPUI to intercept here — keeping the two pasteboards in step
    /// is the only way in, and it is what the Simulator app's own "Automatically Sync
    /// Pasteboard" does.
    fn sync_ios_pasteboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(udid) = self.selected_ios_device_udid.clone() else {
            self.ios_pasteboard_sync_task = None;
            return;
        };
        if self.ios_pasteboard_sync_udid.as_deref() == Some(udid.as_str())
            && self.ios_pasteboard_sync_task.is_some()
        {
            return;
        }

        self.ios_pasteboard_sync_udid = Some(udid.clone());
        self.ios_pasteboard_sync_task = Some(cx.spawn_in(window, async move |this, cx| {
            // Seeded from the host so the first tick does not push a clipboard the simulator
            // may already be holding.
            let mut last_synced = read_host_clipboard_text(cx);
            loop {
                cx.background_executor()
                    .timer(IOS_PASTEBOARD_SYNC_INTERVAL)
                    .await;
                if this.update(cx, |_this, _cx| ()).is_err() {
                    return;
                }

                let host_text = read_host_clipboard_text(cx);
                if host_text.is_some() && host_text != last_synced {
                    if let Some(text) = &host_text {
                        simctl_pbcopy(&udid, text).await.log_err();
                    }
                    last_synced = host_text;
                    continue;
                }

                match simctl_pbpaste(&udid).await {
                    Ok(device_text) => {
                        if !device_text.is_empty() && Some(&device_text) != host_text.as_ref() {
                            cx.update(|_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    device_text.clone(),
                                ));
                            })
                            .log_err();
                            last_synced = Some(device_text);
                        }
                    }
                    Err(error) => {
                        log::warn!("não foi possível ler o pasteboard do simulador: {error:#}");
                        // A simulator that crashed fails here first; polling a dead device
                        // every tick would spawn `simctl` forever and leave its frozen view up.
                        #[cfg(target_os = "macos")]
                        {
                            let still_booted = cx
                                .background_spawn(list_ios_simulators())
                                .await
                                .map(|devices| {
                                    devices
                                        .iter()
                                        .any(|device| device.udid == udid && device.is_booted())
                                })
                                .unwrap_or(true);
                            if !still_booted {
                                this.update_in(cx, |this, window, cx| {
                                    this.handle_ios_device_stopped(&udid, window, cx)
                                })
                                .log_err();
                                return;
                            }
                        }
                        cx.background_executor()
                            .timer(IOS_PASTEBOARD_RETRY_INTERVAL)
                            .await;
                    }
                }
            }
        }));
    }

    /// Takes down the view of a simulator that is no longer running and waits for it to
    /// boot again. The old SimulatorKit view stays black or blocks on a dead device, so it
    /// is never reused.
    #[cfg(target_os = "macos")]
    fn handle_ios_device_stopped(&mut self, udid: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(device) = self.ios_devices.iter_mut().find(|device| device.udid == udid) {
            device.state = "Shutdown".to_string();
        }
        if self.selected_ios_device_udid.as_deref() != Some(udid) {
            cx.notify();
            return;
        }
        log::info!("simulador iOS {udid} parou; tirando a view do dock");
        self.remove_ios_simulator_view(window);
        self.stop_ios_pasteboard_sync();
        self.ios_simulator_error = Some(t!("sidebar.ios.simulator_stopped"));
        self.ios_failed_device_udid = None;
        self.watch_for_ios_reboot(window, cx);
        cx.notify();
    }

    #[cfg(target_os = "macos")]
    fn watch_for_ios_reboot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ios_reboot_watch_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(IOS_REBOOT_POLL_INTERVAL)
                    .await;
                let Ok(devices) = cx.background_spawn(list_ios_simulators()).await else {
                    continue;
                };
                let done = this.update_in(cx, |this, window, cx| {
                    // Someone else already took over (the retry button or the agent).
                    if this.ios_device_discovery_task.is_some() || this.ios_simulator_error.is_none()
                    {
                        return true;
                    }
                    let selected = this.selected_ios_device_udid.clone();
                    let booted = selected
                        .as_ref()
                        .filter(|udid| {
                            devices
                                .iter()
                                .any(|device| &&device.udid == udid && device.is_booted())
                        })
                        .cloned()
                        .or_else(|| {
                            devices
                                .iter()
                                .find(|device| device.is_booted())
                                .map(|device| device.udid.clone())
                        });
                    let Some(booted) = booted else {
                        return false;
                    };
                    this.adopt_ios_devices(devices.clone(), window, cx);
                    if selected.as_deref() != Some(booted.as_str()) {
                        this.select_ios_device(booted, window, cx);
                    }
                    true
                });
                if done.unwrap_or(true) {
                    break;
                }
            }
            this.update(cx, |this, _| this.ios_reboot_watch_task = None)
                .log_err();
        }));
    }

    fn stop_ios_pasteboard_sync(&mut self) {
        self.ios_pasteboard_sync_task = None;
        self.ios_pasteboard_sync_udid = None;
    }

    /// Pastes the host clipboard into whatever the emulator has focused. Typing the text is
    /// what pasting looks like from the host's side, and unlike `KEYCODE_PASTE` it does not
    /// depend on the device clipboard already holding the right thing.
    fn paste_into_android_device(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        self.with_android_sdk_manager(cx, |manager, cx| {
            manager.paste_text(&text, cx);
        });
    }

    /// Copies on the device, then mirrors the device clipboard onto the host when Android
    /// allows it to be read.
    fn copy_from_android_device(&mut self, cx: &mut Context<Self>) {
        let Some(manager) = self.android_sdk_manager.clone() else {
            return;
        };
        let copy = manager.update(cx, |manager, cx| manager.copy_from_device(cx));
        cx.spawn(async move |_this, cx| {
            if let Some(text) = copy.await {
                cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(text)));
            }
        })
        .detach();
    }

    fn return_ios_simulator_to_home(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(udid) = self.selected_ios_device_udid.clone() else {
            self.ios_simulator_error = Some(t!("sidebar.ios.select_booted_simulator"));
            cx.notify();
            return;
        };
        let project = workspace.read(cx).project().clone();
        let Some(project_directory) = project
            .read(cx)
            .active_project_directory(cx)
            .map(|path| path.to_path_buf())
        else {
            self.ios_simulator_error = Some(t!("sidebar.devices.no_project_directory"));
            cx.notify();
            return;
        };
        let fs = project.read(cx).fs().clone();
        let this = cx.weak_entity();
        let workspace = workspace.clone();

        window
            .spawn(cx, async move |cx| {
                let result = async {
                    let bundle_identifier =
                        resolve_expo_bundle_identifier(fs, project_directory, DevicePlatform::Ios)
                            .await?;
                    let output = smol::process::Command::new("xcrun")
                        .args(["simctl", "terminate", &udid, &bundle_identifier])
                        .output()
                        .await
                        .with_context(|| {
                            t!(
                                "sidebar.errors.command_run_failed",
                                command = "xcrun simctl terminate"
                            )
                        })?;
                    anyhow::ensure!(
                        output.status.success(),
                        t!(
                            "sidebar.errors.command_failed",
                            command = "xcrun simctl terminate",
                            details = String::from_utf8_lossy(&output.stderr).trim()
                        )
                    );
                    anyhow::Ok(bundle_identifier)
                }
                .await;

                this.update_in(cx, |this, _window, cx| match result {
                    Ok(bundle_identifier) => {
                        this.ios_simulator_error = None;
                        workspace.update(cx, |workspace, cx| {
                            struct ReturnIosSimulatorHomeSuccessToast;
                            workspace.show_toast(
                                Toast::new(
                                    NotificationId::unique::<ReturnIosSimulatorHomeSuccessToast>(),
                                    t!("sidebar.ios.app_closed", app = bundle_identifier)
                                        .to_string(),
                                )
                                .autohide(),
                                cx,
                            );
                        });
                        cx.notify();
                    }
                    Err(error) => {
                        let message = t!(
                            "sidebar.ios.return_home_failed",
                            error = format!("{error:#}")
                        );
                        this.ios_simulator_error = Some(message.clone());
                        workspace.update(cx, |workspace, cx| {
                            struct ReturnIosSimulatorHomeErrorToast;
                            workspace.show_toast(
                                Toast::new(
                                    NotificationId::unique::<ReturnIosSimulatorHomeErrorToast>(),
                                    message.to_string(),
                                )
                                .autohide(),
                                cx,
                            );
                        });
                        cx.notify();
                    }
                })
                .log_err();
            })
            .detach();
    }

    fn launch_installed_expo_ios(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(udid) = self.selected_ios_device_udid.clone() else {
            self.ios_simulator_error = Some(t!("sidebar.ios.select_booted_simulator"));
            cx.notify();
            return;
        };
        let project = workspace.read(cx).project().clone();
        let Some(project_directory) = project
            .read(cx)
            .active_project_directory(cx)
            .map(|path| path.to_path_buf())
        else {
            return;
        };
        let fs = project.read(cx).fs().clone();
        let this = cx.weak_entity();
        let workspace = workspace.clone();

        window
            .spawn(cx, async move |cx| {
                let result = async {
                    let bundle_identifier =
                        resolve_expo_bundle_identifier(fs, project_directory, DevicePlatform::Ios)
                            .await?;
                    // Terminate is best-effort — the app may not be running.
                    let _ = smol::process::Command::new("xcrun")
                        .args(["simctl", "terminate", &udid, &bundle_identifier])
                        .output()
                        .await;
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    let output = smol::process::Command::new("xcrun")
                        .args(["simctl", "launch", &udid, &bundle_identifier])
                        .output()
                        .await
                        .with_context(|| {
                            t!(
                                "sidebar.errors.command_run_failed",
                                command = "xcrun simctl launch"
                            )
                        })?;
                    anyhow::ensure!(
                        output.status.success(),
                        t!(
                            "sidebar.errors.command_failed",
                            command = "xcrun simctl launch",
                            details = String::from_utf8_lossy(&output.stderr).trim()
                        )
                    );
                    anyhow::Ok(bundle_identifier)
                }
                .await;

                this.update_in(cx, |this, _window, cx| match result {
                    Ok(bundle_identifier) => {
                        this.ios_simulator_error = None;
                        workspace.update(cx, |workspace, cx| {
                            struct LaunchInstalledIosAppSuccessToast;
                            workspace.show_toast(
                                Toast::new(
                                    NotificationId::unique::<LaunchInstalledIosAppSuccessToast>(),
                                    t!("sidebar.ios.app_opened", app = bundle_identifier)
                                        .to_string(),
                                )
                                .autohide(),
                                cx,
                            );
                        });
                        cx.notify();
                    }
                    Err(error) => {
                        let message =
                            t!("sidebar.ios.open_app_failed", error = format!("{error:#}"));
                        this.ios_simulator_error = Some(message.clone());
                        workspace.update(cx, |workspace, cx| {
                            struct LaunchInstalledIosAppErrorToast;
                            workspace.show_toast(
                                Toast::new(
                                    NotificationId::unique::<LaunchInstalledIosAppErrorToast>(),
                                    message.to_string(),
                                )
                                .autohide(),
                                cx,
                            );
                        });
                        cx.notify();
                    }
                })
                .log_err();
            })
            .detach();
    }

    fn screenshot_ios_simulator(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(udid) = self.selected_ios_device_udid.clone() else {
            self.ios_simulator_error = Some(t!("sidebar.ios.select_booted_simulator"));
            cx.notify();
            return;
        };
        let workspace = workspace.clone();
        let this = cx.weak_entity();

        window
            .spawn(cx, async move |cx| {
                let tmp_path = std::env::temp_dir().join("zed_simulator_screenshot.png");

                let screenshot_result = smol::process::Command::new("xcrun")
                    .args([
                        "simctl",
                        "io",
                        &udid,
                        "screenshot",
                        &tmp_path.to_string_lossy(),
                    ])
                    .output()
                    .await;

                let result = match screenshot_result {
                    Ok(output) if output.status.success() => copy_png_to_clipboard(&tmp_path).await,
                    Ok(output) => Err(anyhow::anyhow!(t!(
                        "sidebar.errors.command_failed",
                        command = "xcrun simctl screenshot",
                        details = String::from_utf8_lossy(&output.stderr).trim()
                    ))),
                    Err(error) => Err(anyhow::anyhow!(t!(
                        "sidebar.devices.screenshot_failed",
                        error = format!("{error:#}")
                    ))),
                };

                this.update_in(cx, |this, _window, cx| match result {
                    Ok(()) => {
                        this.ios_simulator_error = None;
                        workspace.update(cx, |workspace, cx| {
                            show_screenshot_toast(workspace, tmp_path.clone(), cx);
                        });
                        cx.notify();
                    }
                    Err(error) => {
                        this.ios_simulator_error = Some(format!("{error:#}").into());
                        cx.notify();
                    }
                })
                .log_err();
            })
            .detach();
    }

    fn screenshot_android_emulator(
        &mut self,
        workspace: &Entity<Workspace>,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.android_sdk_manager.clone() else {
            return;
        };
        let screenshot = manager.read(cx).screenshot(cx);
        let workspace = workspace.downgrade();
        cx.spawn(async move |_this, cx| {
            let result = async {
                let path = screenshot.await?;
                copy_png_to_clipboard(&path).await?;
                anyhow::Ok(path)
            }
            .await;
            workspace
                .update(cx, |workspace, cx| match result {
                    Ok(path) => show_screenshot_toast(workspace, path, cx),
                    Err(error) => show_device_toast(
                        workspace,
                        t!(
                            "sidebar.devices.screenshot_failed",
                            error = format!("{error:#}")
                        ),
                        cx,
                    ),
                })
                .log_err();
        })
        .detach();
    }

    fn launch_installed_expo_android(
        &mut self,
        workspace: &Entity<Workspace>,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.android_sdk_manager.clone() else {
            return;
        };
        let project = workspace.read(cx).project().clone();
        let Some(project_directory) = project
            .read(cx)
            .active_project_directory(cx)
            .map(|path| path.to_path_buf())
        else {
            return;
        };
        let fs = project.read(cx).fs().clone();
        let workspace = workspace.downgrade();
        let manager = manager.downgrade();

        cx.spawn(async move |_this, cx| {
            let result = async {
                let package =
                    resolve_expo_bundle_identifier(fs, project_directory, DevicePlatform::Android)
                        .await?;
                let launch = manager.read_with(cx, |manager, cx| {
                    manager.launch_package(package.clone(), cx)
                })?;
                launch.await?;
                anyhow::Ok(package)
            }
            .await;
            workspace
                .update(cx, |workspace, cx| match result {
                    Ok(package) => show_device_toast(
                        workspace,
                        t!("sidebar.android.app_opened", app = package),
                        cx,
                    ),
                    Err(error) => show_device_toast(
                        workspace,
                        t!(
                            "sidebar.android.open_app_failed",
                            error = format!("{error:#}")
                        ),
                        cx,
                    ),
                })
                .log_err();
        })
        .detach();
    }

    fn show_archive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hide_ios_simulator_view(window);
        let side = match self.side(cx) {
            SidebarSide::Left => "left",
            SidebarSide::Right => "right",
        };
        telemetry::event!("Thread History Viewed", side = side);

        let Some(active_workspace) = self
            .multi_workspace
            .upgrade()
            .map(|w| w.read(cx).workspace().clone())
        else {
            return;
        };
        let Some(agent_panel) = active_workspace.read(cx).panel::<AgentPanel>(cx) else {
            return;
        };

        let agent_server_store = active_workspace
            .read(cx)
            .project()
            .read(cx)
            .agent_server_store()
            .downgrade();

        let agent_connection_store = agent_panel.read(cx).connection_store().downgrade();

        let archive_view = cx.new(|cx| {
            ThreadsArchiveView::new(
                active_workspace.downgrade(),
                agent_connection_store.clone(),
                agent_server_store.clone(),
                window,
                cx,
            )
        });

        let subscription = cx.subscribe_in(
            &archive_view,
            window,
            |this, _, event: &ThreadsArchiveViewEvent, window, cx| match event {
                ThreadsArchiveViewEvent::Close => {
                    this.show_thread_list(window, cx);
                }
                ThreadsArchiveViewEvent::Activate { thread } => {
                    this.open_thread_from_archive(thread.clone(), window, cx);
                }
                ThreadsArchiveViewEvent::CancelRestore { thread_id } => {
                    this.restoring_tasks.remove(thread_id);
                }
                ThreadsArchiveViewEvent::Import => {
                    this.show_thread_import_modal("thread_history", window, cx);
                }
                ThreadsArchiveViewEvent::NewThread => {
                    this.show_thread_list(window, cx);
                    if let Some(workspace) = this.active_workspace(cx) {
                        this.create_new_entry(&workspace, window, cx);
                    }
                }
            },
        );

        self._subscriptions.push(subscription);
        self.view = SidebarView::Archive(archive_view.clone());
        archive_view.update(cx, |view, cx| view.focus_filter_editor(window, cx));
        self.serialize(cx);
        cx.notify();
    }

    fn show_thread_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hide_ios_simulator_view(window);
        self.view = SidebarView::ThreadList;
        self._subscriptions.clear();
        let handle = self.filter_editor.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        self.serialize(cx);
        cx.notify();
    }
}

#[cfg(not(target_os = "macos"))]
async fn list_ios_simulators() -> anyhow::Result<Vec<IosSimulatorDevice>> {
    anyhow::bail!(t!("sidebar.ios.macos_only"))
}

#[cfg(target_os = "macos")]
/// Every available iOS simulator, whether or not it is booted, so the device
/// picker can offer them all. Booted devices come first because those are the
/// ones that can be shown without waiting on a boot.
async fn list_ios_simulators() -> anyhow::Result<Vec<IosSimulatorDevice>> {
    let output = smol::process::Command::new("xcrun")
        .args(["simctl", "list", "devices", "available", "--json"])
        .output()
        .await
        .with_context(|| {
            t!(
                "sidebar.errors.command_run_failed",
                command = "xcrun simctl"
            )
        })?;
    anyhow::ensure!(
        output.status.success(),
        t!(
            "sidebar.errors.command_failed",
            command = "xcrun simctl",
            details = String::from_utf8_lossy(&output.stderr).trim()
        )
    );

    let devices: SimctlDeviceList = serde_json::from_slice(&output.stdout)
        .with_context(|| t!("sidebar.ios.invalid_device_data"))?;
    let mut available_devices: Vec<_> = devices
        .devices
        .into_iter()
        .filter(|(runtime, _)| runtime.contains("SimRuntime.iOS"))
        .flat_map(|(runtime, devices)| {
            let os_version = ios_runtime_version(&runtime);
            devices.into_iter().map(move |mut device| {
                device.os_version = os_version.clone();
                device
            })
        })
        .collect();
    available_devices.sort_by(|left, right| {
        let booted = right.is_booted().cmp(&left.is_booted());
        booted.then_with(|| left.name.cmp(&right.name))
    });
    Ok(available_devices)
}

/// The device to open on first use, when the user has not picked one yet.
fn default_ios_device(devices: &[IosSimulatorDevice]) -> Option<&IosSimulatorDevice> {
    devices
        .iter()
        .find(|device| device.is_booted())
        .or_else(|| devices.iter().find(|device| device.name == "iPhone 16e"))
        .or_else(|| {
            devices
                .iter()
                .find(|device| device.name.starts_with("iPhone"))
        })
        .or_else(|| devices.first())
}

/// Reads the simulator's appearance when `appearance` is `None`, otherwise sets it to `light`
/// or `dark`. Both only work on a booted device.
async fn simctl_appearance(udid: &str, appearance: Option<&str>) -> anyhow::Result<String> {
    let mut arguments = vec!["simctl", "ui", udid, "appearance"];
    arguments.extend(appearance);
    let output = smol::process::Command::new("xcrun")
        .args(&arguments)
        .output()
        .await
        .with_context(|| {
            t!(
                "sidebar.errors.command_run_failed",
                command = "xcrun simctl ui"
            )
        })?;
    anyhow::ensure!(
        output.status.success(),
        t!(
            "sidebar.errors.command_failed",
            command = "xcrun simctl ui",
            details = String::from_utf8_lossy(&output.stderr).trim()
        )
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Boots `udid` and waits until the device finishes booting, so the caller can
/// connect SimulatorKit to a display that is actually producing frames.
async fn boot_ios_simulator(udid: &str) -> anyhow::Result<()> {
    let output = smol::process::Command::new("xcrun")
        .args(["simctl", "boot", udid])
        .output()
        .await
        .with_context(|| t!("sidebar.ios.boot_failed"))?;
    // Booting an already-booted device is a success for our purposes.
    anyhow::ensure!(
        output.status.success() || String::from_utf8_lossy(&output.stderr).contains("Booted"),
        t!(
            "sidebar.errors.command_failed",
            command = "xcrun simctl boot",
            details = String::from_utf8_lossy(&output.stderr).trim()
        )
    );
    let output = smol::process::Command::new("xcrun")
        .args(["simctl", "bootstatus", udid, "-b"])
        .output()
        .await
        .with_context(|| t!("sidebar.ios.boot_wait_failed"))?;
    anyhow::ensure!(
        output.status.success(),
        t!(
            "sidebar.errors.command_failed",
            command = "xcrun simctl bootstatus",
            details = String::from_utf8_lossy(&output.stderr).trim()
        )
    );
    Ok(())
}

fn read_host_clipboard_text(cx: &mut AsyncApp) -> Option<String> {
    cx.update(|cx| cx.read_from_clipboard())
        .and_then(|item| item.text())
}

/// Writes `text` onto the simulator's own pasteboard.
async fn simctl_pbcopy(udid: &str, text: &str) -> anyhow::Result<()> {
    let mut child = smol::process::Command::new("xcrun")
        .args(["simctl", "pbcopy", udid])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| {
            t!(
                "sidebar.errors.command_run_failed",
                command = "xcrun simctl pbcopy"
            )
        })?;
    if let Some(stdin) = child.stdin.as_mut() {
        use smol::io::AsyncWriteExt as _;
        stdin.write_all(text.as_bytes()).await.with_context(|| {
            t!(
                "sidebar.errors.command_write_failed",
                command = "xcrun simctl pbcopy"
            )
        })?;
        stdin.close().await.ok();
    }
    let output = child.output().await.with_context(|| {
        t!(
            "sidebar.errors.command_did_not_finish",
            command = "xcrun simctl pbcopy"
        )
    })?;
    anyhow::ensure!(
        output.status.success(),
        t!(
            "sidebar.errors.command_failed",
            command = "xcrun simctl pbcopy",
            details = String::from_utf8_lossy(&output.stderr).trim()
        )
    );
    Ok(())
}

/// Reads the simulator's own pasteboard.
async fn simctl_pbpaste(udid: &str) -> anyhow::Result<String> {
    let output = smol::process::Command::new("xcrun")
        .args(["simctl", "pbpaste", udid])
        .output()
        .await
        .with_context(|| {
            t!(
                "sidebar.errors.command_run_failed",
                command = "xcrun simctl pbpaste"
            )
        })?;
    anyhow::ensure!(
        output.status.success(),
        t!(
            "sidebar.errors.command_failed",
            command = "xcrun simctl pbpaste",
            details = String::from_utf8_lossy(&output.stderr).trim()
        )
    );
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// A control in the devices toolbar, inert until a device is up.
fn device_toolbar_button(
    id: &'static str,
    icon: IconName,
    tooltip: SharedString,
    device_ready: bool,
) -> IconButton {
    IconButton::new(id, icon)
        .icon_size(IconSize::Small)
        .size(ButtonSize::Medium)
        .height(DEVICE_TOOL_SIZE.into())
        .width(DEVICE_TOOL_SIZE)
        .aria_label(tooltip.clone())
        .tooltip(Tooltip::text(tooltip))
        .disabled(!device_ready)
}

/// Reports the outcome of a device action. Every such message shares one notification id, so
/// a second action replaces the first message instead of stacking toasts.
/// "Copied", with a button that also keeps the screenshot as a note.
fn show_screenshot_toast(
    workspace: &mut Workspace,
    image_path: PathBuf,
    cx: &mut Context<Workspace>,
) {
    struct ScreenshotToast;
    let weak_workspace = workspace.weak_handle();
    workspace.show_toast(
        Toast::new(
            NotificationId::unique::<ScreenshotToast>(),
            t!("sidebar.devices.screenshot_copied").to_string(),
        )
        .on_click(
            t!("notes.images.save_to_note").to_string(),
            move |_window, cx| {
                let Some(workspace) = weak_workspace.upgrade() else {
                    return;
                };
                let roots =
                    workspace.update(cx, |workspace, cx| notes::worktree_roots(workspace, cx));
                let saved = notes::save_screenshot_as_note(image_path.clone(), roots, cx);
                let weak_workspace = workspace.downgrade();
                cx.spawn(async move |cx| {
                    let message = match saved.await {
                        Ok(_) => t!("notes.images.saved_to_note"),
                        Err(error) => t!(
                            "sidebar.devices.screenshot_failed",
                            error = format!("{error:#}")
                        ),
                    };
                    weak_workspace.update(cx, |workspace, cx| {
                        show_device_toast(workspace, message, cx)
                    })
                })
                .detach_and_log_err(cx);
            },
        ),
        cx,
    );
}

fn show_device_toast(
    workspace: &mut Workspace,
    message: impl Into<SharedString>,
    cx: &mut Context<Workspace>,
) {
    struct DeviceActionToast;
    workspace.show_toast(
        Toast::new(
            NotificationId::unique::<DeviceActionToast>(),
            message.into().to_string(),
        )
        .autohide(),
        cx,
    );
}

/// Puts a PNG on the macOS pasteboard as an image rather than as a file path, so it can be
/// pasted straight into a chat or an editor.
async fn copy_png_to_clipboard(path: &Path) -> anyhow::Result<()> {
    let output = smol::process::Command::new("osascript")
        .args([
            "-e",
            &format!(
                "set the clipboard to (read (POSIX file \"{}\") as «class PNGf»)",
                path.to_string_lossy()
            ),
        ])
        .output()
        .await
        .with_context(|| t!("sidebar.devices.clipboard_failed"))?;
    anyhow::ensure!(
        output.status.success(),
        t!(
            "sidebar.devices.clipboard_failed_details",
            details = String::from_utf8_lossy(&output.stderr).trim()
        )
    );
    Ok(())
}

/// Where each platform keeps the identifier Expo installs the app under.
impl DevicePlatform {
    fn expo_identifier_pointer(self) -> &'static str {
        match self {
            DevicePlatform::Ios => "/ios/bundleIdentifier",
            DevicePlatform::Android => "/android/package",
        }
    }
}

fn expo_bundle_identifier(
    app_config: &serde_json::Value,
    platform: DevicePlatform,
) -> anyhow::Result<String> {
    let expo_config = app_config.get("expo").unwrap_or(app_config);
    let pointer = platform.expo_identifier_pointer();
    expo_config
        .pointer(pointer)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .with_context(|| {
            t!(
                "sidebar.expo.missing_identifier",
                field = pointer.trim_start_matches('/').replace('/', ".")
            )
        })
}

const METRO_PORT: u16 = 8081;
const METRO_READY_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpoScript {
    /// Metro (`expo start`).
    Start,
    /// Build, install and open the app (`expo run:<platform>`).
    Run,
}

async fn resolve_expo_command(
    fs: Arc<dyn Fs>,
    project_directory: &Path,
    platform: DevicePlatform,
    script: ExpoScript,
    device_id: Option<String>,
) -> (String, Vec<String>) {
    let package_manager = if fs.is_file(&project_directory.join("yarn.lock")).await {
        "yarn"
    } else if fs.is_file(&project_directory.join("pnpm-lock.yaml")).await {
        "pnpm"
    } else if fs.is_file(&project_directory.join("bun.lockb")).await
        || fs.is_file(&project_directory.join("bun.lock")).await
    {
        "bun"
    } else {
        "npm"
    };
    let scripts: HashSet<String> = fs
        .load(&project_directory.join("package.json"))
        .await
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|package| {
            package
                .get("scripts")?
                .as_object()
                .map(|scripts| scripts.keys().cloned().collect())
        })
        .unwrap_or_default();
    let platform_name = match platform {
        DevicePlatform::Ios => "ios",
        DevicePlatform::Android => "android",
    };
    let (script_name, extra, expo_arguments) = match script {
        ExpoScript::Start => {
            let extra: Vec<String> = match platform {
                DevicePlatform::Android => vec!["--android".to_string()],
                DevicePlatform::Ios => Vec::new(),
            };
            (
                "start",
                extra,
                vec!["expo".to_string(), "start".to_string()],
            )
        }
        ExpoScript::Run => {
            let extra: Vec<String> = device_id
                .map(|id| vec!["--device".to_string(), id])
                .unwrap_or_default();
            (
                platform_name,
                extra,
                vec!["expo".to_string(), format!("run:{platform_name}")],
            )
        }
    };
    if scripts.contains(script_name) {
        let mut arguments = match package_manager {
            "yarn" => vec![script_name.to_string()],
            _ => vec!["run".to_string(), script_name.to_string()],
        };
        // npm only forwards arguments after `--`.
        if package_manager == "npm" && !extra.is_empty() {
            arguments.push("--".to_string());
        }
        arguments.extend(extra);
        (package_manager.to_string(), arguments)
    } else {
        let mut arguments = expo_arguments;
        arguments.extend(extra);
        ("npx".to_string(), arguments)
    }
}

async fn wait_for_port(executor: BackgroundExecutor, port: u16, timeout: Duration) -> bool {
    let started = std::time::Instant::now();
    loop {
        let reachable = executor
            .spawn(async move {
                std::net::TcpStream::connect_timeout(
                    &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                    Duration::from_millis(300),
                )
                .is_ok()
            })
            .await;
        if reachable {
            return true;
        }
        if started.elapsed() > timeout {
            return false;
        }
        executor.timer(Duration::from_millis(500)).await;
    }
}

async fn resolve_expo_bundle_identifier(
    fs: Arc<dyn Fs>,
    project_directory: PathBuf,
    platform: DevicePlatform,
) -> anyhow::Result<String> {
    let app_config_typescript_path = project_directory.join("app.config.ts");
    let app_config_javascript_path = project_directory.join("app.config.js");
    let app_json_path = project_directory.join("app.json");
    let (app_config_path, is_json_config) = if fs.is_file(&app_config_typescript_path).await {
        (app_config_typescript_path, false)
    } else if fs.is_file(&app_config_javascript_path).await {
        (app_config_javascript_path, false)
    } else if fs.is_file(&app_json_path).await {
        (app_json_path, true)
    } else {
        anyhow::bail!(t!(
            "sidebar.expo.config_not_found",
            directory = project_directory.display()
        ));
    };

    if is_json_config {
        let app_config = fs
            .load(&app_config_path)
            .await
            .with_context(|| t!("sidebar.expo.read_failed", path = app_config_path.display()))?;
        let app_config: serde_json::Value =
            serde_json::from_str(&app_config).with_context(|| t!("sidebar.expo.parse_failed"))?;
        expo_bundle_identifier(&app_config, platform)
    } else {
        let expo_cli_path = project_directory.join("node_modules/.bin/expo");
        anyhow::ensure!(
            fs.is_file(&expo_cli_path).await,
            t!("sidebar.expo.cli_not_found", path = expo_cli_path.display())
        );
        let output = smol::process::Command::new(&expo_cli_path)
            .current_dir(&project_directory)
            .args(["config", "--json"])
            .output()
            .await
            .with_context(|| {
                t!(
                    "sidebar.expo.evaluate_failed",
                    path = app_config_path.display()
                )
            })?;
        anyhow::ensure!(
            output.status.success(),
            t!(
                "sidebar.expo.evaluate_failed_details",
                path = app_config_path.display(),
                details = String::from_utf8_lossy(&output.stderr).trim()
            )
        );
        let app_config: serde_json::Value = serde_json::from_slice(&output.stdout)
            .with_context(|| t!("sidebar.expo.invalid_config"))?;
        expo_bundle_identifier(&app_config, platform)
    }
}

fn render_import_onboarding_banner(
    id: impl Into<SharedString>,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    button_label: impl Into<SharedString>,
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_import: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let id: SharedString = id.into();
    let bg = cx.theme().colors().text_accent;

    v_flex()
        .min_w_0()
        .w_full()
        .p_2()
        .border_t_1()
        .border_color(cx.theme().colors().border)
        .bg(linear_gradient(
            360.,
            linear_color_stop(bg.opacity(0.06), 1.),
            linear_color_stop(bg.opacity(0.), 0.),
        ))
        .child(
            h_flex()
                .min_w_0()
                .w_full()
                .gap_1()
                .items_start()
                .justify_between()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .child(Label::new(title).size(LabelSize::Small)),
                )
                .child(
                    IconButton::new(
                        SharedString::from(format!("close-{id}-onboarding")),
                        IconName::Close,
                    )
                    .icon_size(IconSize::Small)
                    .on_click(on_dismiss),
                ),
        )
        .child(
            Label::new(description)
                .size(LabelSize::Small)
                .color(Color::Muted)
                .mb_2(),
        )
        .child(
            Button::new(SharedString::from(format!("import-{id}")), button_label)
                .full_width()
                .style(ButtonStyle::OutlinedCustom(cx.theme().colors().border))
                .label_size(LabelSize::Small)
                .start_icon(
                    Icon::new(IconName::Download)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .on_click(on_import),
        )
}

impl WorkspaceSidebar for Sidebar {
    fn width(&self, _cx: &App) -> Pixels {
        self.width
    }

    fn retains_project_group(
        &self,
        old_worktree_paths: &WorktreePaths,
        new_git_worktree_paths: &WorktreePaths,
        cx: &App,
    ) -> bool {
        let thread_store = ThreadMetadataStore::global(cx).read(cx);
        let terminal_store = TerminalThreadMetadataStore::global(cx).read(cx);
        let git_paths = |worktree_paths: &WorktreePaths| {
            legacy_delta_main_paths(worktree_paths)
                .unwrap_or_else(|| worktree_paths.main_worktree_path_list().clone())
        };
        let old_group_paths = old_worktree_paths.main_worktree_path_list();
        let old_folder_paths = old_worktree_paths.folder_path_list();
        let old_git_paths = old_folder_paths
            .ordered_paths()
            .map(|old_folder_path| {
                new_git_worktree_paths
                    .ordered_pairs()
                    .find(|(_, folder_path)| *folder_path == old_folder_path)
                    .map(|(git_main_path, _)| git_main_path.clone())
            })
            .collect::<Option<Vec<_>>>()
            .map(|git_main_paths| PathList::new(&git_main_paths))
            .unwrap_or_else(|| git_paths(old_worktree_paths));
        let repository_changed = old_git_paths != *new_git_worktree_paths.main_worktree_path_list();
        let stays_in_old_group = |worktree_paths: &WorktreePaths| {
            worktree_paths.folder_path_list() != old_folder_paths
                && (!repository_changed || git_paths(worktree_paths) != old_git_paths)
        };
        thread_store
            .entries_for_main_worktree_path(old_group_paths, None)
            .any(|thread| {
                stays_in_old_group(&thread.worktree_paths)
                    && (!thread.is_draft()
                        || agent_ui::draft_prompt_store::display_label_for_draft(
                            None,
                            thread.thread_id,
                            cx,
                        )
                        .is_some())
            })
            || terminal_store
                .entries_for_main_worktree_path(old_group_paths, None)
                .any(|terminal| stays_in_old_group(&terminal.worktree_paths))
    }

    fn set_width(&mut self, width: Option<Pixels>, cx: &mut Context<Self>) {
        // `None` is the reset gesture, which hands the width back to the setting.
        self.width_set_by_user = width.is_some();
        self.width = width
            .unwrap_or_else(|| AgentSettings::get_global(cx).threads_sidebar.default_width)
            .clamp(THREADS_LIST_MIN_WIDTH, THREADS_LIST_MAX_WIDTH);
        cx.notify();
    }

    fn has_notifications(&self, _cx: &App) -> bool {
        !self.contents.notified_threads.is_empty() || !self.contents.notified_terminals.is_empty()
    }

    fn is_threads_list_view_active(&self) -> bool {
        matches!(self.view, SidebarView::ThreadList)
    }

    fn show_devices(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.devices_only {
            self.show_devices_view(window, cx);
        }
    }

    fn on_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hide_ios_simulator_view(window);
        for instance in &self.device_instances {
            instance.update(cx, |instance, _cx| instance.hide_ios_simulator_view(window));
        }
    }

    fn side(&self, cx: &App) -> SidebarSide {
        AgentSettings::get_global(cx).sidebar_side()
    }

    fn prepare_for_focus(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.selection = None;
        cx.notify();
    }

    fn toggle_thread_switcher(
        &mut self,
        select_last: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_thread_switcher_impl(select_last, window, cx);
    }

    fn cycle_project(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_project_impl(forward, window, cx);
    }

    fn cycle_thread(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_thread_impl(forward, window, cx);
    }

    fn serialized_state(&self, _cx: &App) -> Option<String> {
        let serialized = SerializedSidebar {
            width: self.width_set_by_user.then(|| f32::from(self.width)),
            width_set_by_user: self.width_set_by_user,
            active_view: match self.view {
                SidebarView::ThreadList => SerializedSidebarView::ThreadList,
                SidebarView::Archive(_) => SerializedSidebarView::History,
                SidebarView::Devices => SerializedSidebarView::Devices,
            },
            pinned_agents: self.pinned_agents.clone(),
            agents_section_collapsed: self.agents_section_collapsed,
            flows_section_collapsed: self.flows_section_collapsed,
            hidden_device_tabs: self.hidden_device_tabs.clone(),
        };
        serde_json::to_string(&serialized).ok()
    }

    fn restore_serialized_state(
        &mut self,
        state: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(serialized) = serde_json::from_str::<SerializedSidebar>(state).log_err() {
            // Legacy widths other than the old 300-pixel default imply a manual resize
            if let Some(width) = serialized
                .width
                .filter(|width| serialized.width_set_by_user || *width != 300.0)
            {
                self.width = px(width).clamp(THREADS_LIST_MIN_WIDTH, THREADS_LIST_MAX_WIDTH);
                self.width_set_by_user = true;
            }
            self.pinned_agents = serialized.pinned_agents;
            self.agents_section_collapsed = serialized.agents_section_collapsed;
            self.flows_section_collapsed = serialized.flows_section_collapsed;
            self.hidden_device_tabs = serialized.hidden_device_tabs;
            self.hidden_device_tabs
                .retain(|kind| DeviceInstanceKind::ALL.contains(kind));
            self.hidden_device_tabs.dedup();
            if self.hidden_device_tabs.len() >= DeviceInstanceKind::ALL.len() {
                self.hidden_device_tabs.clear();
            }
            if let Some(kind) = self.visible_device_tabs().first().copied()
                && self
                    .hidden_device_tabs
                    .contains(&self.device_instance_kind())
            {
                self.device_platform = kind.platform();
            }
            match serialized.active_view {
                SerializedSidebarView::History => {
                    cx.defer_in(window, |this, window, cx| {
                        this.show_archive(window, cx);
                    });
                }
                SerializedSidebarView::Devices if self.devices_only => {
                    self.show_devices_view(window, cx)
                }
                SerializedSidebarView::Devices => {
                    self.view = SidebarView::ThreadList;
                }
                SerializedSidebarView::ThreadList => {}
            }
        }
        cx.notify();
    }
}

impl gpui::EventEmitter<workspace::SidebarEvent> for Sidebar {}
impl gpui::EventEmitter<PanelEvent> for Sidebar {}

impl Panel for Sidebar {
    fn persistent_name() -> &'static str {
        "DevicesPanel"
    }

    fn panel_key() -> &'static str {
        "devices_panel"
    }

    fn position(&self, _window: &Window, cx: &App) -> DockPosition {
        if self.devices_only {
            DockPosition::Devices
        } else {
            match AgentSettings::get_global(cx).sidebar_side() {
                SidebarSide::Left => DockPosition::Left,
                SidebarSide::Right => DockPosition::Right,
            }
        }
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        if self.devices_only {
            position == DockPosition::Devices
        } else {
            matches!(position, DockPosition::Left | DockPosition::Right)
        }
    }

    fn set_position(
        &mut self,
        position: DockPosition,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.devices_only {
            return;
        }

        let side = match position {
            DockPosition::Left => settings::SidebarDockPosition::Left,
            DockPosition::Bottom | DockPosition::Devices | DockPosition::Right => {
                settings::SidebarDockPosition::Right
            }
        };
        let fs = <dyn Fs>::global(cx);
        settings::update_settings_file(fs, cx, move |settings, _cx| {
            settings
                .agent
                .get_or_insert_default()
                .set_threads_sidebar_position(Some(side));
        });
    }

    fn default_size(&self, _window: &Window, cx: &App) -> Pixels {
        if self.devices_only {
            px(420.0)
        } else {
            AgentSettings::get_global(cx).threads_sidebar.default_width
        }
    }

    fn min_size(&self, _window: &Window, _cx: &App) -> Option<Pixels> {
        Some(THREADS_LIST_MIN_WIDTH)
    }

    fn initial_size_state(&self, _window: &Window, _cx: &App) -> PanelSizeState {
        PanelSizeState {
            size: Some(self.width),
            flex: None,
        }
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !active {
            self.hide_ios_simulator_view(window);
            for instance in &self.device_instances {
                instance.update(cx, |instance, _cx| instance.hide_ios_simulator_view(window));
            }
        }
    }

    fn draws_own_cards(&self, _cx: &App) -> bool {
        self.devices_only && self.device_instance_split
    }

    fn icon(&self, _window: &Window, _cx: &App) -> Option<IconName> {
        self.devices_only.then_some(IconName::Smartphone)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        let label = match i18n::current_language() {
            i18n::Language::English => "Devices",
            i18n::Language::PortugueseBrazil => "Dispositivos",
        };
        self.devices_only.then_some(label)
    }

    fn toggle_action(&self) -> Box<dyn gpui::Action> {
        Box::new(OpenDevices)
    }

    fn activation_priority(&self) -> u32 {
        4
    }

    fn enabled(&self, cx: &App) -> bool {
        // The devices sidebar follows the window's active project, which can't be read while
        // the dock asks from inside a workspace update, so it goes by the profile alone.
        AgentSettings::get_global(cx).enabled(cx)
            && (!self.devices_only
                || task_agents::toolkit_enabled_in_profile(task_agents::toolkit_ids::DEVICES, cx))
    }
}

impl Focusable for Sidebar {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Sidebar {
    /// Places the panel's own instance and the ones opened with the + button side by side,
    /// each in its own card. Every other sidebar renders `own_instance` alone.
    fn lay_out_device_instances(&self, own_instance: AnyElement, cx: &App) -> AnyElement {
        let hosts_instances = self.devices_only && self.device_instance_host.is_none();
        if !hosts_instances || (!self.device_instance_split && !self.own_device_instance_closed) {
            return own_instance;
        }

        h_flex()
            .size_full()
            .gap(px(WorkspaceSettings::get_global(cx).card_gap.max(0.0)))
            .when(!self.own_device_instance_closed, |this| {
                this.child(own_instance)
            })
            .children(
                self.device_instances
                    .iter()
                    .map(|instance| div().flex_1().min_w_0().h_full().child(instance.clone())),
            )
            .into_any_element()
    }
}

impl Render for Sidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui_font = theme_settings::setup_ui_font(window, cx);
        self.track_android_rendered_frame(window, cx);
        let sticky_header = self.render_sticky_header(window, cx);

        // The devices-only instance lives in a dock, which already draws the card around it,
        // unless it shares the dock with other instances and each draws its own.
        let is_island = !self.devices_only;
        let draws_device_card = self.devices_only && self.device_instance_split;
        let device_instance_focused = draws_device_card && self.device_instance_focused(window, cx);

        let island_half_gap = px(WorkspaceSettings::get_global(cx).card_gap.max(0.0)) / 2.;

        let color = cx.theme().colors();

        let no_open_projects = !self.contents.has_open_projects;
        let no_search_results = self.contents.entries.is_empty();

        let own_instance = v_flex()
            .size_full()
            .overflow_hidden()
            .bg(color.panel_background)
            .when(is_island || draws_device_card, |this| {
                this.workspace_card(cx)
            })
            .when(draws_device_card, |this| {
                this.flex_1()
                    .min_w_0()
                    .when(device_instance_focused, |this| {
                        this.border_color(color.border_focused)
                    })
                    // Clicking anywhere in an instance makes it the focused one, unless
                    // something inside (the emulator screen) already took focus.
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            if !this.device_instance_focused(window, cx) {
                                this.focus_handle.focus(window, cx);
                            }
                        }),
                    )
            })
            .map(|this| match &self.view {
                SidebarView::ThreadList => this
                    .child(self.render_sidebar_header(no_open_projects, window, cx))
                    .when(!no_open_projects, |this| {
                        this.child(self.render_agents_section(window, cx))
                            .children(self.render_flows_section(cx))
                    })
                    .map(|this| {
                        if no_open_projects {
                            this.child(self.render_empty_state(cx))
                        } else {
                            this.child(
                                v_flex()
                                    .relative()
                                    .flex_1()
                                    .overflow_hidden()
                                    .child(
                                        list(
                                            self.list_state.clone(),
                                            cx.processor(Self::render_list_entry),
                                        )
                                        .flex_1()
                                        .size_full(),
                                    )
                                    .when(no_search_results, |this| {
                                        this.child(self.render_no_results(cx))
                                    })
                                    .when_some(sticky_header, |this, header| this.child(header))
                                    .custom_scrollbars(
                                        Scrollbars::new(ScrollAxes::Vertical)
                                            .tracked_scroll_handle(&self.list_state),
                                        window,
                                        cx,
                                    ),
                            )
                        }
                    }),
                SidebarView::Archive(archive_view) => this.child(archive_view.clone()),
                SidebarView::Devices => this.child(self.render_devices_view(window, cx)),
            })
            .map(|this| {
                if matches!(self.view, SidebarView::Devices) {
                    return this;
                }

                let show_acp = self.should_render_acp_import_onboarding(cx);
                let show_cross_channel = self.should_render_cross_channel_import_onboarding(cx);

                let verbose = *self
                    .import_banners_use_verbose_labels
                    .get_or_insert(show_acp && show_cross_channel);

                this.when(show_acp, |this| {
                    this.child(self.render_acp_import_onboarding(verbose, cx))
                })
                .when(show_cross_channel, |this| {
                    this.child(self.render_cross_channel_import_onboarding(verbose, cx))
                })
            })
            .child(self.render_sidebar_bottom_bar(cx))
            .into_any_element();

        v_flex()
            .id("workspace-sidebar")
            .key_context(self.dispatch_context(window, cx))
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::editor_move_down))
            .on_action(cx.listener(Self::editor_move_up))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::expand_selected_entry))
            .on_action(cx.listener(Self::collapse_selected_entry))
            .on_action(cx.listener(Self::toggle_selected_fold))
            .on_action(cx.listener(Self::fold_all))
            .on_action(cx.listener(Self::unfold_all))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::archive_selected_thread))
            .on_action(cx.listener(Self::rename_selected_thread))
            .on_action(cx.listener(Self::new_thread_in_group))
            .on_action(cx.listener(Self::new_terminal_thread))
            .on_action(cx.listener(Self::toggle_archive))
            .on_action(cx.listener(Self::focus_sidebar_filter))
            .on_action(cx.listener(Self::on_toggle_thread_switcher))
            .on_action(cx.listener(Self::on_next_project))
            .on_action(cx.listener(Self::on_previous_project))
            .on_action(cx.listener(Self::on_next_thread))
            .on_action(cx.listener(Self::on_previous_thread))
            .on_action(cx.listener(|this, _: &OpenRecent, window, cx| {
                this.recent_projects_popover_handle.toggle(window, cx);
            }))
            .font(ui_font)
            .size_full()
            // Like every workspace card, the island is inset by half the card gap; the window
            // container adds the other half at the edges.
            .when(is_island, |this| this.p(island_half_gap))
            .child(self.lay_out_device_instances(own_instance, cx))
    }
}

fn all_thread_infos_for_workspace(
    workspace: &Entity<Workspace>,
    cx: &App,
) -> impl Iterator<Item = ActiveThreadInfo> {
    let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
        return None.into_iter().flatten();
    };
    let agent_panel = agent_panel.read(cx);
    let threads = agent_panel
        .conversation_views()
        .into_iter()
        .filter_map(|conversation_view| {
            let is_waiting_for_input = conversation_view
                .read(cx)
                .root_thread_is_waiting_for_input(cx);
            let conversation_thread_id = conversation_view.read(cx).parent_id();
            let thread_view = conversation_view.read(cx).root_thread_view()?;
            let thread_view_ref = thread_view.read(cx);
            let thread = thread_view_ref.thread.read(cx);

            let icon = thread_view_ref.agent_icon;
            let icon_from_external_svg = thread_view_ref.agent_icon_from_external_svg.clone();
            let title = thread
                .title()
                .unwrap_or_else(|| DEFAULT_THREAD_TITLE.into());
            let is_title_generating = thread_view_ref
                .as_native_thread(cx)
                .is_some_and(|native_thread| native_thread.read(cx).is_generating_title());
            let session_id = thread.session_id().clone();
            let is_background = agent_panel.is_retained_thread(&conversation_thread_id);

            let status = if is_waiting_for_input {
                AgentThreadStatus::WaitingForConfirmation
            } else if thread.had_error() {
                AgentThreadStatus::Error
            } else {
                match thread.status() {
                    ThreadStatus::Unconfirmed => AgentThreadStatus::Unconfirmed,
                    ThreadStatus::Generating => AgentThreadStatus::Running,
                    ThreadStatus::Idle => AgentThreadStatus::Completed,
                }
            };

            let diff_stats = thread.action_log().read(cx).diff_stats(cx);

            Some(ActiveThreadInfo {
                session_id,
                title,
                status,
                icon,
                icon_from_external_svg,
                is_background,
                is_title_generating,
                diff_stats,
            })
        });

    Some(threads).into_iter().flatten()
}

/// Lets a scene show the devices panel as a tab of a slot.
pub fn register_panel_item(cx: &mut App) {
    workspace::register_panel_item::<Sidebar>(cx);
}

/// Registers the agent toolkits this crate owns: the devices of the Devices dock.
pub fn register_agent_toolkits(cx: &mut App) {
    device_toolkit::register_toolkit(cx);
}

pub fn dump_workspace_info(
    workspace: &mut Workspace,
    _: &DumpWorkspaceInfo,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<Workspace>,
) {
    use std::fmt::Write;

    let mut output = String::new();
    let this_entity = cx.entity();

    let multi_workspace = workspace.multi_workspace().and_then(|weak| weak.upgrade());
    let workspaces: Vec<gpui::Entity<Workspace>> = match &multi_workspace {
        Some(mw) => mw.read(cx).workspaces().cloned().collect(),
        None => vec![this_entity.clone()],
    };
    let active_workspace = multi_workspace
        .as_ref()
        .map(|mw| mw.read(cx).workspace().clone());

    writeln!(output, "MultiWorkspace: {} workspace(s)", workspaces.len()).ok();

    if let Some(mw) = &multi_workspace {
        let keys: Vec<_> = mw.read(cx).project_group_keys();
        writeln!(output, "Project group keys ({}):", keys.len()).ok();
        for key in keys {
            writeln!(output, "  - {key:?}").ok();
        }
    }

    writeln!(output).ok();

    for (index, ws) in workspaces.iter().enumerate() {
        let is_active = active_workspace.as_ref() == Some(ws);
        writeln!(
            output,
            "--- Workspace {index}{} ---",
            if is_active { " (active)" } else { "" }
        )
        .ok();

        // project_group_key_for_workspace internally reads the workspace,
        // so we can only call it for workspaces other than this_entity
        // (which is already being updated).
        if let Some(mw) = &multi_workspace {
            if *ws == this_entity {
                let workspace_key = workspace.project_group_key(cx);
                writeln!(output, "ProjectGroupKey: {workspace_key:?}").ok();
            } else {
                let effective_key = mw.read(cx).project_group_key_for_workspace(ws, cx);
                let workspace_key = ws.read(cx).project_group_key(cx);
                if effective_key != workspace_key {
                    writeln!(
                        output,
                        "ProjectGroupKey (multi_workspace): {effective_key:?}"
                    )
                    .ok();
                    writeln!(
                        output,
                        "ProjectGroupKey (workspace, DISAGREES): {workspace_key:?}"
                    )
                    .ok();
                } else {
                    writeln!(output, "ProjectGroupKey: {effective_key:?}").ok();
                }
            }
        } else {
            let workspace_key = workspace.project_group_key(cx);
            writeln!(output, "ProjectGroupKey: {workspace_key:?}").ok();
        }

        // The action handler is already inside an update on `this_entity`,
        // so we must avoid a nested read/update on that same entity.
        if *ws == this_entity {
            dump_single_workspace(workspace, &mut output, cx);
        } else {
            ws.read_with(cx, |ws, cx| {
                dump_single_workspace(ws, &mut output, cx);
            });
        }
    }

    let project = workspace.project().clone();
    cx.spawn_in(window, async move |_this, cx| {
        let buffer = project
            .update(cx, |project, cx| project.create_buffer(None, false, cx))
            .await?;

        buffer.update(cx, |buffer, cx| {
            buffer.set_text(output, cx);
        });

        let buffer = cx.new(|cx| {
            editor::MultiBuffer::singleton(buffer, cx).with_title("Workspace Info".into())
        });

        _this.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(
                Box::new(cx.new(|cx| {
                    let mut editor =
                        editor::Editor::for_multibuffer(buffer, Some(project.clone()), window, cx);
                    editor.set_read_only(true);
                    editor.set_should_serialize(false, cx);
                    editor.set_breadcrumb_header("Workspace Info".into());
                    editor
                })),
                None,
                true,
                window,
                cx,
            );
        })
    })
    .detach_and_log_err(cx);
}

fn dump_single_workspace(workspace: &Workspace, output: &mut String, cx: &gpui::App) {
    use std::fmt::Write;

    writeln!(output, "--- Layout ---").ok();
    write!(output, "{}", workspace.dump_layout(cx)).ok();
    writeln!(output, "--- /Layout ---\n").ok();

    let workspace_db_id = workspace.database_id();
    match workspace_db_id {
        Some(id) => writeln!(output, "Workspace DB ID: {id:?}").ok(),
        None => writeln!(output, "Workspace DB ID: (none)").ok(),
    };

    let project = workspace.project().read(cx);

    let repos: Vec<_> = project
        .repositories(cx)
        .values()
        .map(|repo| repo.read(cx).snapshot())
        .collect();

    writeln!(output, "Worktrees:").ok();
    for worktree in project.worktrees(cx) {
        let worktree = worktree.read(cx);
        let abs_path = worktree.abs_path();
        let visible = worktree.is_visible();

        let repo_info = repos
            .iter()
            .find(|snapshot| abs_path.starts_with(&*snapshot.work_directory_abs_path));

        let is_linked = repo_info.map(|s| s.is_linked_worktree()).unwrap_or(false);
        let main_worktree_path = repo_info.and_then(|s| s.main_worktree_abs_path());
        let branch = repo_info.and_then(|s| s.branch.as_ref().map(|b| b.ref_name.clone()));

        write!(output, "  - {}", abs_path.display()).ok();
        if !visible {
            write!(output, " (hidden)").ok();
        }
        if let Some(branch) = &branch {
            write!(output, " [branch: {branch}]").ok();
        }
        if is_linked {
            if let Some(main_worktree_path) = main_worktree_path {
                write!(
                    output,
                    " [linked worktree -> {}]",
                    main_worktree_path.display()
                )
                .ok();
            } else {
                write!(output, " [linked worktree]").ok();
            }
        }
        writeln!(output).ok();
    }

    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
        let panel = panel.read(cx);

        let panel_workspace_id = panel.workspace_id();
        if panel_workspace_id != workspace_db_id {
            writeln!(
                output,
                "  \u{26a0} workspace ID mismatch! panel has {panel_workspace_id:?}, workspace has {workspace_db_id:?}"
            )
            .ok();
        }

        if let Some(thread) = panel.active_agent_thread(cx) {
            let thread = thread.read(cx);
            let title = thread.title().unwrap_or_else(|| "(untitled)".into());
            let session_id = thread.session_id();
            let status = match thread.status() {
                ThreadStatus::Unconfirmed => "unconfirmed",
                ThreadStatus::Idle => "idle",
                ThreadStatus::Generating => "generating",
            };
            let entry_count = thread.entries().len();
            write!(output, "Active thread: {title} (session: {session_id})").ok();
            write!(output, " [{status}, {entry_count} entries").ok();
            if panel
                .active_conversation_view()
                .is_some_and(|conversation_view| {
                    conversation_view
                        .read(cx)
                        .root_thread_is_waiting_for_input(cx)
                })
            {
                write!(output, ", awaiting confirmation").ok();
            }
            writeln!(output, "]").ok();
        } else {
            writeln!(output, "Active thread: (none)").ok();
        }

        let background_threads = panel.retained_threads();
        if !background_threads.is_empty() {
            writeln!(
                output,
                "Background threads ({}): ",
                background_threads.len()
            )
            .ok();
            for (session_id, conversation_view) in background_threads {
                if let Some(thread_view) = conversation_view.read(cx).root_thread_view() {
                    let thread = thread_view.read(cx).thread.read(cx);
                    let title = thread.title().unwrap_or_else(|| "(untitled)".into());
                    let status = match thread.status() {
                        ThreadStatus::Unconfirmed => "unconfirmed",
                        ThreadStatus::Idle => "idle",
                        ThreadStatus::Generating => "generating",
                    };
                    let entry_count = thread.entries().len();
                    write!(output, "  - {title} (thread: {session_id:?})").ok();
                    write!(output, " [{status}, {entry_count} entries").ok();
                    if conversation_view
                        .read(cx)
                        .root_thread_is_waiting_for_input(cx)
                    {
                        write!(output, ", awaiting confirmation").ok();
                    }
                    writeln!(output, "]").ok();
                } else {
                    writeln!(output, "  - (not connected) (thread: {session_id:?})").ok();
                }
            }
        }
    } else {
        writeln!(output, "Agent panel: not loaded").ok();
    }

    writeln!(output).ok();
}
