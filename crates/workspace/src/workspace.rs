pub mod active_file_name;
pub mod dock;
pub mod history_manager;
pub mod invalid_item_view;
pub mod item;
mod modal_layer;
mod multi_workspace;
#[cfg(test)]
mod multi_workspace_tests;
pub mod notifications;
pub mod pane;
pub mod pane_group;
pub mod panel_item;
pub mod path_list {
    pub use util::path_list::{PathList, SerializedPathList};
}
pub mod path_link;
mod persistence;
pub mod scene;
pub mod searchable;
pub mod security_modal;
pub mod shared_screen;
pub use shared_screen::SharedScreen;
pub mod focus_follows_mouse;
mod status_bar;
pub mod tasks;
mod theme_preview;
mod toast_layer;
mod toolbar;
pub mod welcome;
pub mod workspace_error;
mod workspace_settings;

pub use dock::Panel;
pub use multi_workspace::{
    CloseWorkspaceSidebar, FocusWorkspaceSidebar, MoveProjectDown, MoveProjectToNewWindow,
    MoveProjectUp, MultiWorkspace, MultiWorkspaceEvent, NewThread, NextProject, NextThread,
    OpenDevices, PreviousProject, PreviousThread, ProjectGroup, ProjectGroupKey, RemovalIntent,
    SerializedProjectGroupState, Sidebar, SidebarEvent, SidebarHandle, SidebarRenderState,
    SidebarSide, ToggleWorkspaceSidebar, sidebar_side_context_menu,
};
pub use path_list::{PathList, SerializedPathList};
pub use remote::RemoteConnectionIdentity;
pub use toast_layer::{ToastAction, ToastLayer, ToastView};

use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, anyhow};
use client::{
    ChannelId, Client, ErrorExt, ParticipantIndex, Status, TypedEnvelope, User, UserStore,
    proto::{self, ErrorCode, PanelId, PeerId},
};
use collections::{HashMap, HashSet, TypeIdHashMap, hash_map};
use dock::{Dock, DockPosition, PanelButtons, PanelHandle, RESIZE_HANDLE_SIZE};
use fs::Fs;
use futures::{
    Future, FutureExt, StreamExt,
    channel::{
        mpsc::{self, UnboundedReceiver, UnboundedSender},
        oneshot,
    },
    future::{Shared, try_join_all},
};
use gpui::{
    Action, AnyEntity, AnyView, AnyWeakView, App, AppContext, AsyncApp, AsyncWindowContext, Axis,
    Bounds, ClipboardItem, Context, Corners, CursorStyle, Decorations, DragMoveEvent, Entity,
    EntityId, EventEmitter, FocusHandle, Focusable, Global, HitboxBehavior, Hsla, KeyContext,
    Keystroke, ManagedView, MouseButton, PathPromptOptions, Point, PromptLevel, Render, ResizeEdge,
    Size, Stateful, Subscription, SystemWindowTabController, Task, TaskExt, Tiling, WeakEntity,
    WindowBounds, WindowHandle, WindowId, WindowOptions, actions, canvas, point, relative, size,
    transparent_black,
};
pub use history_manager::*;
use invalid_item_view::InvalidItemView;
pub use item::{
    FollowableItem, FollowableItemHandle, Item, ItemHandle, ItemSettings, PreviewTabsSettings,
    ProjectItem, SerializableItem, SerializableItemHandle, WeakItemHandle,
};
use itertools::Itertools;
use language::{Buffer, LanguageRegistry, Rope, language_settings::all_language_settings};
pub use modal_layer::*;
use node_runtime::NodeRuntime;
use notifications::{
    DetachAndPromptErr, Notifications, dismiss_app_notification,
    simple_message_notification::MessageNotification,
};
pub use pane::ContentKind;
pub use pane::*;
pub use pane_group::{
    ActivePaneDecorator, HANDLE_HITBOX_SIZE, Member, PaneAxis, PaneGroup, PaneRenderContext,
    SplitDirection, workspace_card_gap,
};
pub use panel_item::PanelItem;
pub use persistence::{
    RecentWorkspace, WorkspaceDb, dedupe_recent_workspaces, delete_unloaded_items,
    model::{
        DockData, DockStructure, ItemId, MultiWorkspaceState, SerializedMultiWorkspace,
        SerializedProjectGroup, SerializedWorkspaceLocation, SessionWorkspace,
    },
    read_serialized_multi_workspaces,
};
use persistence::{SerializedWindowBounds, model::SerializedWorkspace};
use postage::stream::Stream;
use project::{
    DirectoryLister, PathChange, Project, ProjectEntryId, ProjectHost, ProjectPath, ResolvedPath,
    UpdatedEntriesSet, Worktree, WorktreeId, WorktreeSettings,
    debugger::{breakpoint_store::BreakpointStoreEvent, session::ThreadStatus},
    git_store::{GitStoreEvent, RepositoryEvent},
    project_settings::ProjectSettings,
    toolchain_store::ToolchainStoreEvent,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use release_channel::ReleaseChannel;
use remote::{
    RemoteClientDelegate, RemoteConnection, RemoteConnectionOptions,
    remote_client::ConnectionIdentifier,
};
use schemars::JsonSchema;
use serde::Deserialize;
use session::AppSession;
use settings::{
    CenteredPaddingSettings, DefaultOpenBehavior, Settings, SettingsLocation, SettingsStore,
    update_settings_file,
};

use sqlez::{
    bindable::{Bind, Column, StaticColumnCount},
    statement::Statement,
};
use status_bar::StatusBar;
pub use status_bar::{
    HideStatusItem, StatusBarItemSize, StatusItemView, TOOLKITS, ToolkitDomain, ToolkitEntry,
    ToolkitInfo, add_hide_button_entry, status_bar_item_height, toolkit_ids,
};
use std::{
    any::TypeId,
    borrow::Cow,
    cell::{Cell, RefCell},
    cmp,
    collections::VecDeque,
    env,
    hash::Hash,
    path::{Path, PathBuf},
    process::ExitStatus,
    rc::Rc,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicUsize},
    },
    time::Duration,
};
use task::{DebugScenario, SharedTaskContext, SpawnInTerminal};
use theme::{ActiveTheme, SystemAppearance};
use theme_settings::ThemeSettings;
pub use toolbar::{
    PaneSearchBarCallbacks, Toolbar, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView,
};
pub use ui;
use ui::{KeyBinding, Window, prelude::*};
use url::Url;
use util::{
    ResultExt, TryFutureExt,
    paths::{PathStyle, SanitizedPath},
    rel_path::RelPath,
    serde::default_true,
};
use uuid::Uuid;
pub use workspace_settings::{
    AccessibleMode, AutosaveSetting, BottomDockLayout, EncodingDisplayOptions, FocusFollowsMouse,
    RestoreOnStartupBehavior, StatusBarSettings, TabBarSettings, ToolkitSettings,
    WorkspaceSettings, closing_last_window_quits_app, observe_accessible_mode,
};
use zed_actions::{Spawn, feedback::FileBugReport, theme::ToggleMode as ToggleThemeMode};

use crate::{dock::PanelSizeState, item::ItemBufferKind, notifications::NotificationId};
use crate::{
    persistence::{
        SerializedAxis,
        model::{SerializedItem, SerializedPane, SerializedPaneGroup, add_saved_rows},
    },
    security_modal::SecurityModal,
};

pub const SERIALIZATION_THROTTLE_TIME: Duration = Duration::from_millis(200);
pub const MAX_RECENT_SELECTIONS: usize = 20;

/// Which optional window-title variables are actually referenced by the active
/// template. Used to skip expensive lookups when the template doesn't need them.
struct WindowTitleNeeds {
    file_path: bool,
    relative_path: bool,
    file_stem: bool,
    remote: bool,
    app_name: bool,
    branch: bool,
}

impl WindowTitleNeeds {
    fn from_template(template: &str) -> Self {
        Self {
            file_path: template.contains("${filePath}"),
            relative_path: template.contains("${relativePath}"),
            file_stem: template.contains("${fileStem}"),
            remote: template.contains("${remoteName}") || template.contains("${remoteHost}"),
            app_name: template.contains("${appName}"),
            branch: template.contains("${branch}"),
        }
    }
}

#[derive(Default)]
struct WindowTitleContext {
    project_name: String,
    file_name: Option<String>,
    file_path: Option<String>,
    relative_path: Option<String>,
    file_stem: Option<String>,
    remote_name: Option<String>,
    remote_host: Option<String>,
    app_name: &'static str,
    branch: Option<String>,
}

enum WindowTitleTemplatePart<'a> {
    Literal(&'a str),
    Variable(&'a str),
    Separator,
}

impl WindowTitleContext {
    fn value_for(&self, variable: &str) -> Option<&str> {
        match variable {
            "projectName" => Some(self.project_name.as_str()),
            "fileName" => self.file_name.as_deref(),
            "filePath" => self.file_path.as_deref(),
            "relativePath" => self.relative_path.as_deref(),
            "fileStem" => self.file_stem.as_deref(),
            "remoteName" => self.remote_name.as_deref(),
            "remoteHost" => self.remote_host.as_deref(),
            "appName" => Some(self.app_name),
            "branch" => self.branch.as_deref(),
            // Unknown placeholders collapse like missing values so imported and
            // native templates follow the same rendering rules.
            _ => None,
        }
    }
}

fn parse_window_title_format(template: &str) -> Vec<WindowTitleTemplatePart<'_>> {
    let mut parts = Vec::new();
    let mut start = 0;

    // Keep this placeholder scan in sync with the importer in
    // settings/src/vscode_import.rs.
    while let Some(offset) = template[start..].find("${") {
        let variable_start = start + offset;
        if variable_start > start {
            parts.push(WindowTitleTemplatePart::Literal(
                &template[start..variable_start],
            ));
        }

        let content_start = variable_start + 2;
        let Some(content_end_offset) = template[content_start..].find('}') else {
            parts.push(WindowTitleTemplatePart::Literal(
                &template[variable_start..],
            ));
            return parts;
        };

        let content_end = content_start + content_end_offset;
        let variable = &template[content_start..content_end];
        if variable == "separator" {
            parts.push(WindowTitleTemplatePart::Separator);
        } else {
            parts.push(WindowTitleTemplatePart::Variable(variable));
        }

        start = content_end + 1;
    }

    if start < template.len() {
        parts.push(WindowTitleTemplatePart::Literal(&template[start..]));
    }

    parts
}

fn render_window_title_format(
    template: &str,
    separator: &str,
    context: &WindowTitleContext,
) -> String {
    let parts = parse_window_title_format(template);
    let mut segments = Vec::new();
    let mut current_segment = String::new();

    for part in parts {
        match part {
            WindowTitleTemplatePart::Literal(text) => current_segment.push_str(text),
            WindowTitleTemplatePart::Variable(variable) => {
                if let Some(value) = context.value_for(variable) {
                    current_segment.push_str(value);
                }
            }
            WindowTitleTemplatePart::Separator => {
                if !current_segment.is_empty() {
                    segments.push(std::mem::take(&mut current_segment));
                }
            }
        }
    }

    if !current_segment.is_empty() {
        segments.push(current_segment);
    }

    segments.join(separator)
}

static ASYLUM_WINDOW_SIZE: LazyLock<Option<Size<Pixels>>> = LazyLock::new(|| {
    env::var("ASYLUM_WINDOW_SIZE")
        .ok()
        .as_deref()
        .and_then(parse_pixel_size_env_var)
});

static ASYLUM_WINDOW_POSITION: LazyLock<Option<Point<Pixels>>> = LazyLock::new(|| {
    env::var("ASYLUM_WINDOW_POSITION")
        .ok()
        .as_deref()
        .and_then(parse_pixel_position_env_var)
});

pub trait TerminalProvider {
    fn spawn(
        &self,
        task: SpawnInTerminal,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Option<Result<ExitStatus>>>;
}

pub trait DebuggerProvider {
    // `active_buffer` is used to resolve build task's name against language-specific tasks.
    fn start_session(
        &self,
        definition: DebugScenario,
        task_context: SharedTaskContext,
        active_buffer: Option<Entity<Buffer>>,
        worktree_id: Option<WorktreeId>,
        window: &mut Window,
        cx: &mut App,
    );

    fn spawn_task_or_modal(
        &self,
        workspace: &mut Workspace,
        action: &Spawn,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    );

    fn task_scheduled(&self, cx: &mut App);
    fn debug_scenario_scheduled(&self, cx: &mut App);
    fn debug_scenario_scheduled_last(&self, cx: &App) -> bool;

    fn active_thread_state(&self, cx: &App) -> Option<ThreadStatus>;
}

/// Opens a file or directory.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = workspace)]
pub struct Open {
    /// When true, opens in a new window. When false, adds to the current
    /// window as a new workspace (multi-workspace). When omitted, uses
    /// `default_open_behavior`.
    #[serde(default)]
    pub create_new_window: Option<bool>,
}

impl Open {
    pub const DEFAULT: Self = Self {
        create_new_window: None,
    };
}

impl Default for Open {
    fn default() -> Self {
        Self::DEFAULT
    }
}

actions!(
    workspace,
    [
        /// Activates the next pane in the workspace.
        ActivateNextPane,
        /// Activates the previous pane in the workspace.
        ActivatePreviousPane,
        /// Activates the last pane in the workspace.
        ActivateLastPane,
        /// Moves focus to the next major region of the window (editor, open
        /// panels, status bar), cycling and wrapping around. Intended as a
        /// discoverable, screen-reader-friendly way to navigate the window.
        FocusNextPart,
        /// Moves focus to the previous major region of the window. See
        /// [`FocusNextPart`].
        FocusPreviousPart,
        /// Switches to the next window.
        ActivateNextWindow,
        /// Switches to the previous window.
        ActivatePreviousWindow,
        /// Adds a folder to the current project.
        AddFolderToProject,
        /// Clears all bookmarks in the project.
        ClearBookmarks,
        /// Clears all notifications.
        ClearAllNotifications,
        /// Clears all navigation history, including forward/backward navigation, recently opened files, and recently closed tabs. **This action is irreversible**.
        ClearNavigationHistory,
        /// Closes the active dock.
        CloseActiveDock,
        /// Closes all docks.
        CloseAllDocks,
        /// Toggles all docks.
        ToggleAllDocks,
        /// Closes the current window.
        CloseWindow,
        /// Closes the current project.
        CloseProject,
        /// Opens the feedback dialog.
        Feedback,
        /// Follows the next collaborator in the session.
        FollowNextCollaborator,
        /// Moves the focused panel to the next position.
        MoveFocusedPanelToNextPosition,
        /// Creates a new file.
        NewFile,
        /// Creates a new file in a vertical split.
        NewFileSplitVertical,
        /// Creates a new file in a horizontal split.
        NewFileSplitHorizontal,
        /// Opens a new search.
        NewSearch,
        /// Opens a new window.
        NewWindow,
        /// Opens multiple files.
        OpenFiles,
        /// Opens the current location in terminal.
        OpenInTerminal,
        /// Opens the component preview.
        OpenComponentPreview,
        /// Reopens the most recently dismissed picker in the current window.
        ReopenLastPicker,
        /// Resets the active dock to its default size.
        ResetActiveDockSize,
        /// Resets all open docks to their default sizes.
        ResetOpenDocksSize,
        /// Resets all panes in the center group to equal sizes, preserving the split layout.
        ResetPaneSizes,
        /// Reloads the application
        Reload,
        /// Formats and saves the current file, regardless of the format_on_save setting.
        FormatAndSave,
        /// Saves the current file with a new name.
        SaveAs,
        /// Saves without formatting.
        SaveWithoutFormat,
        /// Shuts down all debug adapters.
        ShutdownDebugAdapters,
        /// Shows the Central: the agents, requests, routines and projects of this window.
        ShowCentral,
        /// Shows the code: the project's editor, panels and docks.
        ShowCode,
        /// Switches the window between the Central and the code.
        ToggleMode,
        /// Suppresses the current notification.
        SuppressNotification,
        /// Toggles the bottom dock.
        ToggleBottomDock,
        /// Toggles the Devices dock.
        ToggleDevicesDock,
        /// Toggles centered layout mode.
        ToggleCenteredLayout,
        /// Toggles edit prediction feature globally for all files.
        ToggleEditPrediction,
        /// Toggles the left dock.
        ToggleLeftDock,
        /// Toggles the right dock.
        ToggleRightDock,
        /// Toggles zoom on the active pane.
        ToggleZoom,
        /// Toggles maximizing the active editor pane within the center area,
        /// hiding other split panes but leaving docks/panels unaffected.
        ToggleEditorZoom,
        /// Toggles read-only mode for the active item (if supported by that item).
        ToggleReadOnlyFile,
        /// Zooms in on the active pane.
        ZoomIn,
        /// Zooms out of the active pane.
        ZoomOut,
        /// If any worktrees are in restricted mode, shows a modal with possible actions.
        /// If the modal is shown already, closes it without trusting any worktree.
        ToggleWorktreeSecurity,
        /// Clears all trusted worktrees, placing them in restricted mode on next open.
        /// Requires restart to take effect on already opened projects.
        /// Also forgets which worktrees were chosen to stay in restricted mode.
        ClearTrustedWorktrees,
        /// Stops following a collaborator.
        Unfollow,
        /// Restores the banner.
        RestoreBanner,
        /// Toggles expansion of the selected item.
        ToggleExpandItem,
    ]
);

/// Activates a specific pane by its index.
#[derive(Clone, Deserialize, PartialEq, JsonSchema, Action)]
#[action(namespace = workspace)]
pub struct ActivatePane(pub usize);

/// Moves an item to a specific pane by index.
#[derive(Clone, Deserialize, PartialEq, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct MoveItemToPane {
    #[serde(default = "default_1")]
    pub destination: usize,
    #[serde(default = "default_true")]
    pub focus: bool,
    #[serde(default)]
    pub clone: bool,
}

fn default_1() -> usize {
    1
}

/// Moves an item to a pane in the specified direction.
#[derive(Clone, Deserialize, PartialEq, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct MoveItemToPaneInDirection {
    #[serde(default = "default_right")]
    pub direction: SplitDirection,
    #[serde(default = "default_true")]
    pub focus: bool,
    #[serde(default)]
    pub clone: bool,
}

/// Creates a new file in a split of the desired direction.
#[derive(Clone, Deserialize, PartialEq, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct NewFileSplit(pub SplitDirection);

fn default_right() -> SplitDirection {
    SplitDirection::Right
}

/// Saves all open files in the workspace.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct SaveAll {
    #[serde(default)]
    pub save_intent: Option<SaveIntent>,
}

/// Saves the current file with the specified options.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct Save {
    #[serde(default)]
    pub save_intent: Option<SaveIntent>,
}

/// Moves Focus to the central panes in the workspace.
#[derive(Clone, Debug, PartialEq, Eq, Action)]
#[action(namespace = workspace)]
pub struct FocusCenterPane;

///  Closes all items and panes in the workspace.
#[derive(Clone, PartialEq, Debug, Deserialize, Default, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct CloseAllItemsAndPanes {
    #[serde(default)]
    pub save_intent: Option<SaveIntent>,
}

/// Closes all inactive tabs and panes in the workspace.
#[derive(Clone, PartialEq, Debug, Deserialize, Default, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct CloseInactiveTabsAndPanes {
    #[serde(default)]
    pub save_intent: Option<SaveIntent>,
}

/// Closes the active item across all panes.
#[derive(Clone, PartialEq, Debug, Deserialize, Default, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct CloseItemInAllPanes {
    #[serde(default)]
    pub save_intent: Option<SaveIntent>,
    #[serde(default)]
    pub close_pinned: bool,
}

/// Sends a sequence of keystrokes to the active element.
#[derive(Clone, Deserialize, PartialEq, JsonSchema, Action)]
#[action(namespace = workspace)]
pub struct SendKeystrokes(pub String);

actions!(
    project_symbols,
    [
        /// Toggles the project symbols search.
        #[action(name = "Toggle")]
        ToggleProjectSymbols
    ]
);

/// Toggles the file finder interface.
#[derive(Default, PartialEq, Eq, Clone, Deserialize, JsonSchema, Action)]
#[action(namespace = file_finder, name = "Toggle")]
#[serde(deny_unknown_fields)]
pub struct ToggleFileFinder {
    #[serde(default)]
    pub separate_history: bool,
    #[serde(default)]
    pub include_ignored: Option<bool>,
}

/// Opens a new terminal in the center.
#[derive(Default, PartialEq, Eq, Clone, Deserialize, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct NewCenterTerminal {
    /// If true, creates a local terminal even in remote projects.
    #[serde(default)]
    pub local: bool,
}

/// Opens a new terminal.
#[derive(Default, PartialEq, Eq, Clone, Deserialize, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct NewTerminal {
    /// If true, creates a local terminal even in remote projects.
    #[serde(default)]
    pub local: bool,
}

/// Increases size of a currently focused dock by a given amount of pixels.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct IncreaseActiveDockSize {
    /// For 0px parameter, uses UI font size value.
    #[serde(default)]
    pub px: u32,
}

/// Decreases size of a currently focused dock by a given amount of pixels.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct DecreaseActiveDockSize {
    /// For 0px parameter, uses UI font size value.
    #[serde(default)]
    pub px: u32,
}

/// Increases size of all currently visible docks uniformly, by a given amount of pixels.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct IncreaseOpenDocksSize {
    /// For 0px parameter, uses UI font size value.
    #[serde(default)]
    pub px: u32,
}

/// Decreases size of all currently visible docks uniformly, by a given amount of pixels.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct DecreaseOpenDocksSize {
    /// For 0px parameter, uses UI font size value.
    #[serde(default)]
    pub px: u32,
}

actions!(
    workspace,
    [
        /// Activates the pane to the left.
        ActivatePaneLeft,
        /// Activates the pane to the right.
        ActivatePaneRight,
        /// Activates the pane above.
        ActivatePaneUp,
        /// Activates the pane below.
        ActivatePaneDown,
        /// Swaps the current pane with the one to the left.
        SwapPaneLeft,
        /// Swaps the current pane with the one to the right.
        SwapPaneRight,
        /// Swaps the current pane with the one above.
        SwapPaneUp,
        /// Swaps the current pane with the one below.
        SwapPaneDown,
        // Swaps the current pane with the first available adjacent pane (searching in order: below, above, right, left) and activates that pane.
        SwapPaneAdjacent,
        /// Move the current pane to be at the far left.
        MovePaneLeft,
        /// Move the current pane to be at the far right.
        MovePaneRight,
        /// Move the current pane to be at the very top.
        MovePaneUp,
        /// Move the current pane to be at the very bottom.
        MovePaneDown,
    ]
);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CloseIntent {
    /// Quit the program entirely.
    Quit,
    /// Close a window.
    CloseWindow,
    /// Replace the workspace in an existing window.
    ReplaceWindow,
}

#[derive(Clone)]
pub struct Toast {
    id: NotificationId,
    message: Cow<'static, str>,
    autohide: bool,
    on_click: Option<(Cow<'static, str>, Arc<dyn Fn(&mut Window, &mut App)>)>,
}

impl Toast {
    pub fn new<I: Into<Cow<'static, str>>>(id: NotificationId, message: I) -> Self {
        Toast {
            id,
            message: message.into(),
            on_click: None,
            autohide: false,
        }
    }

    pub fn on_click<F, M>(mut self, message: M, on_click: F) -> Self
    where
        M: Into<Cow<'static, str>>,
        F: Fn(&mut Window, &mut App) + 'static,
    {
        self.on_click = Some((message.into(), Arc::new(on_click)));
        self
    }

    pub fn autohide(mut self) -> Self {
        self.autohide = true;
        self
    }
}

/// Opens a permalink for the selected file on its Git hosting provider.
pub fn open_file_permalink(
    project: Entity<Project>,
    project_path: ProjectPath,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    handle_file_permalink(project, project_path, workspace, false, window, cx);
}

/// Copies a permalink for the selected file on its Git hosting provider.
pub fn copy_file_permalink(
    project: Entity<Project>,
    project_path: ProjectPath,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    handle_file_permalink(project, project_path, workspace, true, window, cx);
}

fn handle_file_permalink(
    project: Entity<Project>,
    project_path: ProjectPath,
    workspace: WeakEntity<Workspace>,
    copy: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let permalink_task = project.update(cx, |project, cx| {
        project.get_file_permalink(&project_path, cx)
    });

    window
        .spawn(cx, async move |cx| match permalink_task.await {
            Ok(permalink) => {
                cx.update(|_, cx| {
                    if copy {
                        cx.write_to_clipboard(ClipboardItem::new_string(permalink.to_string()));
                    } else {
                        cx.open_url(permalink.as_ref());
                    }
                })
                .ok();
            }
            Err(err) => {
                let action = if copy {
                    "copy file permalink"
                } else {
                    "open file permalink"
                };
                let message = format!("Failed to {action}: {err}");
                anyhow::Result::<()>::Err(err).log_err();

                workspace
                    .update(cx, |workspace, cx| {
                        struct FilePermalinkAction;
                        workspace.show_toast(
                            Toast::new(NotificationId::unique::<FilePermalinkAction>(), message),
                            cx,
                        );
                    })
                    .ok();
            }
        })
        .detach();
}

impl PartialEq for Toast {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.message == other.message
            && self.on_click.is_some() == other.on_click.is_some()
    }
}

/// Opens a new terminal with the specified working directory.
#[derive(Debug, Default, Clone, Deserialize, PartialEq, JsonSchema, Action)]
#[action(namespace = workspace)]
#[serde(deny_unknown_fields)]
pub struct OpenTerminal {
    pub working_directory: PathBuf,
    /// If true, creates a local terminal even in remote projects.
    #[serde(default)]
    pub local: bool,
}

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Hash,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub struct WorkspaceId(i64);

impl WorkspaceId {
    pub fn from_i64(value: i64) -> Self {
        Self(value)
    }
}

impl StaticColumnCount for WorkspaceId {}
impl Bind for WorkspaceId {
    fn bind(&self, statement: &Statement, start_index: i32) -> Result<i32> {
        self.0.bind(statement, start_index)
    }
}
impl Column for WorkspaceId {
    fn column(statement: &mut Statement, start_index: i32) -> Result<(Self, i32)> {
        i64::column(statement, start_index)
            .map(|(i, next_index)| (Self(i), next_index))
            .with_context(|| format!("Failed to read WorkspaceId at index {start_index}"))
    }
}
impl From<WorkspaceId> for i64 {
    fn from(val: WorkspaceId) -> Self {
        val.0
    }
}

fn prompt_and_open_paths(
    app_state: Arc<AppState>,
    options: PathPromptOptions,
    create_new_window: bool,
    cx: &mut App,
) {
    let workspace_window =
        workspace_windows_for_location(&SerializedWorkspaceLocation::Local, cx).next();

    if let Some(workspace_window) = workspace_window {
        workspace_window
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    prompt_for_open_path_and_open(
                        workspace,
                        app_state,
                        options,
                        if create_new_window {
                            OpenPathPromptMode::NewWindow
                        } else {
                            OpenPathPromptMode::CurrentWindow
                        },
                        window,
                        cx,
                    );
                });
            })
            .ok();
    } else {
        let task = Workspace::new_local(
            Vec::new(),
            app_state.clone(),
            None,
            None,
            None,
            OpenMode::Activate,
            cx,
        );
        cx.spawn(async move |cx| {
            let OpenResult { window, .. } = task.await?;
            window.update(cx, |multi_workspace, window, cx| {
                window.activate_window();
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    prompt_for_open_path_and_open(
                        workspace,
                        app_state,
                        options,
                        OpenPathPromptMode::SelectPath,
                        window,
                        cx,
                    );
                });
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }
}

/// Paths picked in this process that belong to another profile, and how to open them there.
pub struct ForeignPaths {
    pub owner_name: SharedString,
    pub open_in_owner: Box<dyn FnOnce(&mut App) -> Task<Result<()>>>,
}

/// Lets the app tell when paths picked in this process belong to another profile, so the
/// open prompt can offer to open them there instead.
pub struct ForeignPathsHandler(pub Arc<dyn Fn(&[PathBuf], &App) -> Option<ForeignPaths>>);

impl Global for ForeignPathsHandler {}

/// Asks where to open `paths` when they belong to another profile. Returns whether they
/// should still be opened in this process.
async fn confirm_opening_foreign_paths(
    paths: &[PathBuf],
    workspace: &WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
) -> Result<bool> {
    let foreign = cx.update(|_, cx| {
        cx.try_global::<ForeignPathsHandler>()
            .and_then(|handler| (handler.0)(paths, cx))
    })?;
    let Some(foreign) = foreign else {
        return Ok(true);
    };
    let open_there = i18n::t!(
        "workspace.foreign_paths.open_there",
        profile = foreign.owner_name
    );
    let open_here = i18n::t!("workspace.foreign_paths.open_here");
    let cancel = i18n::t!("workspace.foreign_paths.cancel");
    let answer = workspace.update_in(cx, |_, window, cx| {
        window.prompt(
            PromptLevel::Info,
            &i18n::t!(
                "workspace.foreign_paths.title",
                profile = foreign.owner_name
            ),
            Some(&i18n::t!("workspace.foreign_paths.detail")),
            &[open_there.as_ref(), open_here.as_ref(), cancel.as_ref()],
            cx,
        )
    })?;
    match answer.await {
        Ok(0) => {
            cx.update(|_, cx| (foreign.open_in_owner)(cx))?.await?;
            Ok(false)
        }
        Ok(1) => Ok(true),
        _ => Ok(false),
    }
}

pub fn prompt_for_open_path_and_open(
    workspace: &mut Workspace,
    app_state: Arc<AppState>,
    options: PathPromptOptions,
    mode: OpenPathPromptMode,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let paths = workspace.prompt_for_open_path(
        options,
        DirectoryLister::Local(workspace.project().clone(), app_state.fs.clone()),
        mode,
        window,
        cx,
    );
    let multi_workspace_handle = window.window_handle().downcast::<MultiWorkspace>();
    cx.spawn_in(window, async move |workspace, cx| {
        let Some(OpenPathPromptResult {
            paths,
            open_in_new_window,
        }) = paths.await.log_err().flatten()
        else {
            return;
        };
        match confirm_opening_foreign_paths(&paths, &workspace, cx).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                log::error!("failed to open the paths in their profile: {error:#}");
                return;
            }
        }
        if !open_in_new_window {
            let is_local = workspace
                .read_with(cx, |workspace, cx| workspace.project().read(cx).is_local())
                .unwrap_or(false);
            if is_local
                && !futures::future::join_all(paths.iter().map(|path| app_state.fs.is_dir(path)))
                    .await
                    .into_iter()
                    .any(|is_directory| is_directory)
            {
                let Ok(task) = workspace.update_in(cx, |workspace, window, cx| {
                    let visible = if workspace
                        .project()
                        .read(cx)
                        .visible_worktrees(cx)
                        .next()
                        .is_none()
                    {
                        OpenVisible::All
                    } else {
                        OpenVisible::None
                    };
                    workspace.open_paths(
                        paths,
                        OpenOptions {
                            visible: Some(visible),
                            ..OpenOptions::default()
                        },
                        None,
                        window,
                        cx,
                    )
                }) else {
                    return;
                };
                for result in task.await.into_iter().flatten() {
                    if let Err(error) = result {
                        workspace
                            .update(cx, |workspace, cx| workspace.show_error(error, cx))
                            .ok();
                    }
                }
                return;
            }
            if let Some(handle) = multi_workspace_handle {
                if let Ok(task) = handle.update(cx, |multi_workspace, window, cx| {
                    multi_workspace.open_project(paths, OpenMode::Activate, window, cx)
                }) {
                    task.await.log_err();
                }
                return;
            }
        }
        if let Ok(task) = workspace.update_in(cx, |_, _, cx| {
            open_paths(
                &paths,
                app_state,
                OpenOptions {
                    open_mode: OpenMode::NewWindow,
                    workspace_matching: WorkspaceMatching::None,
                    ..OpenOptions::default()
                },
                cx,
            )
        }) {
            task.await.log_err();
        }
    })
    .detach();
}

pub fn init(app_state: Arc<AppState>, cx: &mut App) {
    component::init();
    theme_preview::init(cx);
    toast_layer::init(cx);
    history_manager::init(app_state.fs.clone(), cx);

    cx.on_app_quit(flush_windows_serialization_on_quit).detach();

    cx.on_action(|_: &CloseWindow, cx| Workspace::close_global(cx))
        .on_action(|_: &Reload, cx| reload(cx))
        .on_action(|action: &Open, cx: &mut App| {
            let app_state = AppState::global(cx);
            prompt_and_open_paths(
                app_state,
                PathPromptOptions {
                    files: true,
                    directories: true,
                    multiple: true,
                    prompt: None,
                },
                action.create_new_window.unwrap_or_else(|| {
                    matches!(
                        WorkspaceSettings::get_global(cx).default_open_behavior,
                        DefaultOpenBehavior::NewWindow
                    )
                }),
                cx,
            );
        })
        .on_action(|_: &OpenFiles, cx: &mut App| {
            let directories = cx.can_select_mixed_files_and_dirs();
            let app_state = AppState::global(cx);
            prompt_and_open_paths(
                app_state,
                PathPromptOptions {
                    files: true,
                    directories,
                    multiple: true,
                    prompt: None,
                },
                WorkspaceSettings::get_global(cx).default_open_behavior
                    == DefaultOpenBehavior::NewWindow,
                cx,
            );
        });
}

type BuildProjectItemFn =
    fn(AnyEntity, Entity<Project>, Option<&Pane>, &mut Window, &mut App) -> Box<dyn ItemHandle>;

type BuildProjectItemForPathFn =
    fn(
        &Entity<Project>,
        &ProjectPath,
        &mut Window,
        &mut App,
    ) -> Option<Task<Result<(Option<ProjectEntryId>, WorkspaceItemBuilder)>>>;

#[derive(Clone, Default)]
struct ProjectItemRegistry {
    build_project_item_fns_by_type: TypeIdHashMap<BuildProjectItemFn>,
    build_project_item_for_path_fns: Vec<BuildProjectItemForPathFn>,
}

impl ProjectItemRegistry {
    fn register<T: ProjectItem>(&mut self) {
        self.build_project_item_fns_by_type.insert(
            TypeId::of::<T::Item>(),
            |item, project, pane, window, cx| {
                let item = item.downcast().unwrap();
                Box::new(cx.new(|cx| T::for_project_item(project, pane, item, window, cx)))
                    as Box<dyn ItemHandle>
            },
        );
        self.build_project_item_for_path_fns
            .push(|project, project_path, window, cx| {
                let project_path = project_path.clone();
                let is_file = project
                    .read(cx)
                    .entry_for_path(&project_path, cx)
                    .is_some_and(|entry| entry.is_file());
                let entry_abs_path = project.read(cx).absolute_path(&project_path, cx);
                let is_local = project.read(cx).is_local();
                let worktree = project.read(cx).worktree_for_id(project_path.worktree_id, cx);
                let project_item =
                    <T::Item as project::ProjectItem>::try_open(project, &project_path, cx)?;
                let project = project.clone();
                Some(window.spawn(cx, async move |cx| {
                    match project_item.await.with_context(|| {
                        format!(
                            "opening project path {:?}",
                            entry_abs_path.as_deref().unwrap_or(&project_path.path.as_std_path())
                        )
                    }) {
                        Ok(project_item) => {
                            let project_item = project_item;
                            let project_entry_id: Option<ProjectEntryId> =
                                project_item.read_with(cx, project::ProjectItem::entry_id);
                            let build_workspace_item = Box::new(
                                |pane: &mut Pane, window: &mut Window, cx: &mut Context<Pane>| {
                                    Box::new(cx.new(|cx| {
                                        T::for_project_item(
                                            project,
                                            Some(pane),
                                            project_item,
                                            window,
                                            cx,
                                        )
                                    })) as Box<dyn ItemHandle>
                                },
                            ) as Box<_>;
                            Ok((project_entry_id, build_workspace_item))
                        }
                        Err(e) => {
                            log::warn!("Failed to open a project item: {e:#}");
                            if e.error_code() == ErrorCode::Internal {
                                if let Some(abs_path) =
                                    entry_abs_path.as_deref().filter(|_| is_file)
                                {
                                    if let Some(broken_project_item_view) =
                                        cx.update(|window, cx| {
                                            T::for_broken_project_item(
                                                abs_path, is_local, &e, window, cx,
                                            )
                                        })?
                                    {
                                        let broken_project_item_view = if let Some(worktree) = worktree {
                                            broken_project_item_view.with_project_path(worktree, project_path)
                                        } else {
                                            broken_project_item_view
                                        };
                                        let build_workspace_item = Box::new(
                                            move |_: &mut Pane, _: &mut Window, cx: &mut Context<Pane>| {
                                                cx.new(|_| broken_project_item_view).boxed_clone()
                                            },
                                        )
                                        as Box<_>;
                                        return Ok((None, build_workspace_item));
                                    }
                                }
                            }
                            Err(e)
                        }
                    }
                }))
            });
    }

    fn open_path(
        &self,
        project: &Entity<Project>,
        path: &ProjectPath,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<(Option<ProjectEntryId>, WorkspaceItemBuilder)>> {
        let Some(open_project_item) = self
            .build_project_item_for_path_fns
            .iter()
            .rev()
            .find_map(|open_project_item| open_project_item(project, path, window, cx))
        else {
            return Task::ready(Err(anyhow!("cannot open file {:?}", path.path)));
        };
        open_project_item
    }

    fn build_item<T: project::ProjectItem>(
        &self,
        item: Entity<T>,
        project: Entity<Project>,
        pane: Option<&Pane>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Box<dyn ItemHandle>> {
        let build = self
            .build_project_item_fns_by_type
            .get(&TypeId::of::<T>())?;
        Some(build(item.into_any(), project, pane, window, cx))
    }
}

type WorkspaceItemBuilder =
    Box<dyn FnOnce(&mut Pane, &mut Window, &mut Context<Pane>) -> Box<dyn ItemHandle>>;

impl Global for ProjectItemRegistry {}

/// Registers a [ProjectItem] for the app. When opening a file, all the registered
/// items will get a chance to open the file, starting from the project item that
/// was added last.
pub fn register_project_item<I: ProjectItem>(cx: &mut App) {
    cx.default_global::<ProjectItemRegistry>().register::<I>();
}

#[derive(Default)]
pub struct FollowableViewRegistry(TypeIdHashMap<FollowableViewDescriptor>);

struct FollowableViewDescriptor {
    from_state_proto: fn(
        Entity<Workspace>,
        ViewId,
        &mut Option<proto::view::Variant>,
        &mut Window,
        &mut App,
    ) -> Option<Task<Result<Box<dyn FollowableItemHandle>>>>,
    to_followable_view: fn(&AnyView) -> Box<dyn FollowableItemHandle>,
}

impl Global for FollowableViewRegistry {}

impl FollowableViewRegistry {
    pub fn register<I: FollowableItem>(cx: &mut App) {
        cx.default_global::<Self>().0.insert(
            TypeId::of::<I>(),
            FollowableViewDescriptor {
                from_state_proto: |workspace, id, state, window, cx| {
                    I::from_state_proto(workspace, id, state, window, cx).map(|task| {
                        cx.foreground_executor()
                            .spawn(async move { Ok(Box::new(task.await?) as Box<_>) })
                    })
                },
                to_followable_view: |view| Box::new(view.clone().downcast::<I>().unwrap()),
            },
        );
    }

    pub fn from_state_proto(
        workspace: Entity<Workspace>,
        view_id: ViewId,
        mut state: Option<proto::view::Variant>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Task<Result<Box<dyn FollowableItemHandle>>>> {
        cx.update_default_global(|this: &mut Self, cx| {
            this.0.values().find_map(|descriptor| {
                (descriptor.from_state_proto)(workspace.clone(), view_id, &mut state, window, cx)
            })
        })
    }

    pub fn to_followable_view(
        view: impl Into<AnyView>,
        cx: &App,
    ) -> Option<Box<dyn FollowableItemHandle>> {
        let this = cx.try_global::<Self>()?;
        let view = view.into();
        let descriptor = this.0.get(&view.entity_type())?;
        Some((descriptor.to_followable_view)(&view))
    }
}

#[derive(Copy, Clone)]
struct SerializableItemDescriptor {
    deserialize: fn(
        Entity<Project>,
        WeakEntity<Workspace>,
        WorkspaceId,
        ItemId,
        &mut Window,
        &mut Context<Pane>,
    ) -> Task<Result<Box<dyn ItemHandle>>>,
    cleanup: fn(WorkspaceId, Vec<ItemId>, &mut Window, &mut App) -> Task<Result<()>>,
    view_to_serializable_item: fn(AnyView) -> Box<dyn SerializableItemHandle>,
}

#[derive(Default)]
struct SerializableItemRegistry {
    descriptors_by_kind: HashMap<Arc<str>, SerializableItemDescriptor>,
    descriptors_by_type: TypeIdHashMap<SerializableItemDescriptor>,
}

impl Global for SerializableItemRegistry {}

impl SerializableItemRegistry {
    fn deserialize(
        item_kind: &str,
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_item: ItemId,
        window: &mut Window,
        cx: &mut Context<Pane>,
    ) -> Task<Result<Box<dyn ItemHandle>>> {
        let Some(descriptor) = Self::descriptor(item_kind, cx) else {
            return Task::ready(Err(anyhow!(
                "cannot deserialize {}, descriptor not found",
                item_kind
            )));
        };

        (descriptor.deserialize)(project, workspace, workspace_id, item_item, window, cx)
    }

    fn cleanup(
        item_kind: &str,
        workspace_id: WorkspaceId,
        loaded_items: Vec<ItemId>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let Some(descriptor) = Self::descriptor(item_kind, cx) else {
            return Task::ready(Err(anyhow!(
                "cannot cleanup {}, descriptor not found",
                item_kind
            )));
        };

        (descriptor.cleanup)(workspace_id, loaded_items, window, cx)
    }

    fn view_to_serializable_item_handle(
        view: AnyView,
        cx: &App,
    ) -> Option<Box<dyn SerializableItemHandle>> {
        let this = cx.try_global::<Self>()?;
        let descriptor = this.descriptors_by_type.get(&view.entity_type())?;
        Some((descriptor.view_to_serializable_item)(view))
    }

    fn descriptor(item_kind: &str, cx: &App) -> Option<SerializableItemDescriptor> {
        let this = cx.try_global::<Self>()?;
        this.descriptors_by_kind.get(item_kind).copied()
    }
}

pub fn register_serializable_item<I: SerializableItem>(cx: &mut App) {
    let serialized_item_kind = I::serialized_item_kind();

    let registry = cx.default_global::<SerializableItemRegistry>();
    let descriptor = SerializableItemDescriptor {
        deserialize: |project, workspace, workspace_id, item_id, window, cx| {
            let task = I::deserialize(project, workspace, workspace_id, item_id, window, cx);
            cx.foreground_executor()
                .spawn(async { Ok(Box::new(task.await?) as Box<_>) })
        },
        cleanup: |workspace_id, loaded_items, window, cx| {
            I::cleanup(workspace_id, loaded_items, window, cx)
        },
        view_to_serializable_item: |view| Box::new(view.downcast::<I>().unwrap()),
    };
    registry
        .descriptors_by_kind
        .insert(Arc::from(serialized_item_kind), descriptor);
    registry
        .descriptors_by_type
        .insert(TypeId::of::<I>(), descriptor);
}

/// Makes a panel restorable as a pane tab. Call once per panel type at startup,
/// alongside the panel's own registration.
/// Adds a panel that is only created when first opened (the toolkit docks) back to a
/// workspace being restored, without focusing it.
pub type PanelRestorer = fn(&mut Workspace, &mut Window, &mut Context<Workspace>);

#[derive(Default)]
struct LazyPanels(HashMap<&'static str, PanelRestorer>);

impl Global for LazyPanels {}

/// Remembers, per workspace, whether a panel added on demand was open, so it comes back after a
/// restart until its tab is closed.
pub fn register_lazy_panel<T: Panel>(restore: PanelRestorer, cx: &mut App) {
    cx.default_global::<LazyPanels>()
        .0
        .insert(T::persistent_name(), restore);
}

fn lazy_panels_key(workspace_id: WorkspaceId) -> String {
    format!("workspace-lazy-panels-{}", i64::from(workspace_id))
}

pub fn register_panel_item<T: Panel>(cx: &mut App) {
    register_serializable_item::<PanelItem<T>>(cx);
    panel_item::PanelItemRegistry::register::<T>(cx);
}

pub struct AppState {
    pub languages: Arc<LanguageRegistry>,
    pub client: Arc<Client>,
    pub user_store: Entity<UserStore>,
    pub workspace_store: Entity<WorkspaceStore>,
    pub fs: Arc<dyn fs::Fs>,
    pub build_window_options: fn(Option<Uuid>, &mut App) -> WindowOptions,
    pub node_runtime: NodeRuntime,
    pub session: Entity<AppSession>,
}

struct GlobalAppState(Arc<AppState>);

impl Global for GlobalAppState {}

/// Tracks worktree creation progress for the workspace.
/// Read by the title bar to show a loading indicator on the worktree button.
#[derive(Default)]
pub struct ActiveWorktreeCreation {
    pub label: Option<SharedString>,
    pub is_switch: bool,
}

/// Captured workspace state used when switching between worktrees.
/// Stores the layout and open files so they can be restored in the new workspace.
pub struct PreviousWorkspaceState {
    pub dock_structure: DockStructure,
    pub open_file_paths: Vec<PathBuf>,
    pub active_file_path: Option<PathBuf>,
    pub focused_dock: Option<DockPosition>,
}

pub struct WorkspaceStore {
    workspaces: HashSet<(gpui::AnyWindowHandle, WeakEntity<Workspace>)>,
    client: Arc<Client>,
    _subscriptions: Vec<client::Subscription>,
}

#[derive(Copy, Clone, Debug, Hash, Eq, PartialEq, PartialOrd, Ord)]
pub enum CollaboratorId {
    PeerId(PeerId),
    Agent,
}

impl From<PeerId> for CollaboratorId {
    fn from(peer_id: PeerId) -> Self {
        CollaboratorId::PeerId(peer_id)
    }
}

impl From<&PeerId> for CollaboratorId {
    fn from(peer_id: &PeerId) -> Self {
        CollaboratorId::PeerId(*peer_id)
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Debug)]
struct Follower {
    project_id: Option<u64>,
    peer_id: PeerId,
}

impl AppState {
    #[track_caller]
    pub fn global(cx: &App) -> Arc<Self> {
        cx.global::<GlobalAppState>().0.clone()
    }
    pub fn try_global(cx: &App) -> Option<Arc<Self>> {
        cx.try_global::<GlobalAppState>()
            .map(|state| state.0.clone())
    }

    /// Whether any open workspace passes `predicate`. For app-wide stores that should only
    /// keep working while some window still wants them.
    pub fn any_workspace(cx: &App, predicate: impl Fn(&Workspace, &App) -> bool) -> bool {
        Self::try_global(cx).is_some_and(|app_state| {
            app_state
                .workspace_store
                .read(cx)
                .workspaces()
                .any(|workspace| {
                    workspace
                        .upgrade()
                        .is_some_and(|workspace| predicate(workspace.read(cx), cx))
                })
        })
    }
    pub fn set_global(state: Arc<AppState>, cx: &mut App) {
        cx.set_global(GlobalAppState(state));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test(cx: &mut App) -> Arc<Self> {
        use fs::Fs;
        use node_runtime::NodeRuntime;
        use session::Session;
        use settings::SettingsStore;

        if !cx.has_global::<SettingsStore>() {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        }

        let fs = fs::FakeFs::new(cx.background_executor().clone());
        <dyn Fs>::set_global(fs.clone(), cx);
        let languages = Arc::new(LanguageRegistry::test(cx.background_executor().clone()));
        let clock = Arc::new(clock::FakeSystemClock::new());
        let http_client = http_client::FakeHttpClient::with_404_response();
        let client = Client::new(clock, http_client, cx);
        let session = cx.new(|cx| AppSession::new(Session::test(), cx));
        let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));
        let workspace_store = cx.new(|cx| WorkspaceStore::new(client.clone(), cx));

        theme_settings::init(theme::LoadThemes::JustBase, cx);
        client::init(&client, cx);

        Arc::new(Self {
            client,
            fs,
            languages,
            user_store,
            workspace_store,
            node_runtime: NodeRuntime::unavailable(),
            build_window_options: |_, _| Default::default(),
            session,
        })
    }
}

struct DelayedDebouncedEditAction {
    task: Option<Task<()>>,
    cancel_channel: Option<oneshot::Sender<()>>,
}

impl DelayedDebouncedEditAction {
    fn new() -> DelayedDebouncedEditAction {
        DelayedDebouncedEditAction {
            task: None,
            cancel_channel: None,
        }
    }

    fn fire_new<F>(
        &mut self,
        delay: Duration,
        window: &mut Window,
        cx: &mut Context<Workspace>,
        func: F,
    ) where
        F: 'static
            + Send
            + FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) -> Task<Result<()>>,
    {
        if let Some(channel) = self.cancel_channel.take() {
            _ = channel.send(());
        }

        let (sender, mut receiver) = oneshot::channel::<()>();
        self.cancel_channel = Some(sender);

        let previous_task = self.task.take();
        self.task = Some(cx.spawn_in(window, async move |workspace, cx| {
            let mut timer = cx.background_executor().timer(delay).fuse();
            if let Some(previous_task) = previous_task {
                previous_task.await;
            }

            futures::select_biased! {
                _ = receiver => return,
                    _ = timer => {}
            }

            if let Some(result) = workspace
                .update_in(cx, |workspace, window, cx| (func)(workspace, window, cx))
                .log_err()
            {
                result.await.log_err();
            }
        }));
    }
}

pub enum Event {
    /// The window entered a scene, switched to another or went back to the docks.
    SceneChanged,
    PaneAdded(Entity<Pane>),
    PaneRemoved,
    ItemAdded {
        item: Box<dyn ItemHandle>,
    },
    ActiveItemChanged,
    ItemRemoved {
        item_id: EntityId,
    },
    UserSavedItem {
        pane: WeakEntity<Pane>,
        item: Box<dyn WeakItemHandle>,
        save_intent: SaveIntent,
    },
    ContactRequestedJoin(u64),
    WorkspaceCreated(WeakEntity<Workspace>),
    OpenBundledFile {
        text: Cow<'static, str>,
        title: &'static str,
        language: &'static str,
    },
    ZoomChanged,
    ModalOpened,
    Activate,
    PanelAdded(AnyView),
    WorktreeCreationChanged,
}

/// Controls which types of items should be made visible in the project panel
/// when opened.
#[derive(Debug, Clone)]
pub enum OpenVisible {
    /// Make all opened items visible (both files and directories).
    All,
    /// Don't make any opened items visible.
    None,
    /// Only make opened files visible, not directories.
    OnlyFiles,
    /// Only make opened directories visible, not files.
    OnlyDirectories,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OpenPathPromptMode {
    SelectPath,
    CurrentWindow,
    NewWindow,
}

#[derive(Debug)]
pub struct OpenPathPromptResult {
    pub paths: Vec<PathBuf>,
    pub open_in_new_window: bool,
}

enum WorkspaceLocation {
    // Valid local paths or SSH project to serialize
    Location(SerializedWorkspaceLocation, PathList),
    // No valid location found to serialize
    None,
}

type PromptForNewPath = Box<
    dyn Fn(
        &mut Workspace,
        DirectoryLister,
        Option<String>,
        &mut Window,
        &mut Context<Workspace>,
    ) -> oneshot::Receiver<Option<Vec<PathBuf>>>,
>;

type PromptForOpenPath = Box<
    dyn Fn(
        &mut Workspace,
        DirectoryLister,
        OpenPathPromptMode,
        &mut Window,
        &mut Context<Workspace>,
    ) -> oneshot::Receiver<Option<OpenPathPromptResult>>,
>;

#[derive(Default)]
struct DispatchingKeystrokes {
    dispatched: HashSet<Vec<Keystroke>>,
    queue: VecDeque<Keystroke>,
    task: Option<Shared<Task<()>>>,
}

/// Collects everything project-related for a certain window opened.
/// In some way, is a counterpart of a window, as the [`WindowHandle`] could be downcast into `Workspace`.
///
/// A `Workspace` usually consists of 1 or more projects, a central pane group, four docks and a status bar.
/// What should happen to focus when a panel's tab is brought to the front.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RevealPanel {
    Focus,
    /// Mirrors the dock behaviour of toggling focus back to the editor.
    RestoreCenterFocus,
    /// Reveal without moving focus at all, for plain "open this panel" callers.
    LeaveFocus,
}

/// What a window shows: the Central (agents, requests, routines) or the code of its project.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkspaceMode {
    Central,
    #[default]
    Code,
}

impl WorkspaceMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Central => "central",
            Self::Code => "code",
        }
    }

    fn from_str(value: &str) -> Option<Self> {
        match value {
            "central" => Some(Self::Central),
            "code" => Some(Self::Code),
            _ => None,
        }
    }
}

type CentralViewFactory =
    Arc<dyn Fn(WeakEntity<Workspace>, &mut Window, &mut App) -> (AnyView, FocusHandle)>;

struct GlobalCentralViewFactory(CentralViewFactory);

impl Global for GlobalCentralViewFactory {}

/// Lets a crate that depends on `workspace` provide the Central, which the workspace only hosts.
pub fn register_central_view(
    cx: &mut App,
    factory: impl Fn(WeakEntity<Workspace>, &mut Window, &mut App) -> (AnyView, FocusHandle) + 'static,
) {
    cx.set_global(GlobalCentralViewFactory(Arc::new(factory)));
}

/// The Central / Código switch, shared by the Central's sidebar and the project island.
pub fn render_mode_switch(mode: WorkspaceMode, focus_handle: &FocusHandle, cx: &App) -> Div {
    let option = |id: &'static str,
                  icon: IconName,
                  label: SharedString,
                  action: Box<dyn Action>,
                  option_mode: WorkspaceMode| {
        let key_binding = Some(KeyBinding::for_action_in(action.as_ref(), focus_handle, cx));
        // The option drops its shortcut when it's too narrow, so the tooltip still names it.
        let tooltip =
            ui::Tooltip::for_action_title_in(label.clone(), action.as_ref(), focus_handle);
        ui::mode_option(id, icon, label, key_binding, mode == option_mode, cx)
            .tooltip(tooltip)
            .on_click(move |_, window, cx| {
                window.dispatch_action(action.boxed_clone(), cx);
            })
    };
    ui::mode_switch(cx)
        .child(option(
            "mode-central",
            IconName::Sparkle,
            i18n::t!("workspace.mode.central"),
            Box::new(ShowCentral),
            WorkspaceMode::Central,
        ))
        .child(option(
            "mode-code",
            IconName::Code,
            i18n::t!("workspace.mode.code"),
            Box::new(ShowCode),
            WorkspaceMode::Code,
        ))
}

/// The `Workspace` owns everybody's state and serves as a default, "global context",
/// that can be used to register a global action to be triggered from any place in the window.
pub struct Workspace {
    weak_self: WeakEntity<Self>,
    workspace_actions: Vec<Box<dyn Fn(Div, &Workspace, &mut Window, &mut Context<Self>) -> Div>>,
    zoomed: Option<AnyWeakView>,
    previous_dock_drag_coordinates: Option<Point<Pixels>>,
    zoomed_position: Option<DockPosition>,
    maximized_pane: Option<WeakEntity<Pane>>,
    center: PaneGroup,
    left_dock: Entity<Dock>,
    bottom_dock: Entity<Dock>,
    devices_dock: Entity<Dock>,
    right_dock: Entity<Dock>,
    /// Owns every registered panel, so a panel outlives whichever dock or pane is
    /// currently presenting it. Panels like the web preview and the iOS simulator own
    /// native views whose state cannot be rebuilt, so closing their tab must not drop
    /// the entity.
    panels: Vec<Arc<dyn PanelHandle>>,
    /// Indexes [`Self::panels`] by concrete panel type. `panel::<T>` runs inside render
    /// paths, so it must not scan and downcast every registered panel per frame.
    panels_by_type: TypeIdHashMap<Arc<dyn PanelHandle>>,
    /// Maps a panel's entity id to the id of the [`PanelItem`] currently wrapping it,
    /// so a panel is never opened as two tabs.
    panel_items_by_panel: HashMap<EntityId, EntityId>,
    /// Panel tabs from a restored layout whose panel had not been registered yet.
    ///
    /// Restoring the pane tree and registering panels are independent async tasks, so a
    /// tab can be deserialized before its panel exists. Rather than dropping the tab,
    /// the placement is replayed from [`Self::add_panel`].
    pending_panel_tabs: Vec<(Arc<str>, WeakEntity<Pane>)>,
    /// The scene this window shows; `None` shows the docks.
    active_scene: Option<SharedString>,
    /// Which docks were open when the window entered a scene, to reopen on the way out.
    docks_before_scene: Option<Vec<DockPosition>>,
    mode: WorkspaceMode,
    /// Set once the mode is picked in this session, so the saved mode restored afterwards by an
    /// async load does not override it.
    mode_chosen: bool,
    central_view: Option<(AnyView, FocusHandle)>,
    /// The edge of the whole center a dragged tab or pane is over: dropping it there
    /// makes a column or row that spans every other pane.
    center_edge_drop: Option<SplitDirection>,
    panes: Vec<Entity<Pane>>,
    panes_by_item: HashMap<EntityId, WeakEntity<Pane>>,
    active_pane: Entity<Pane>,
    last_active_center_pane: Option<WeakEntity<Pane>>,
    last_active_view_id: Option<proto::ViewId>,
    status_bar: Entity<StatusBar>,
    pub(crate) modal_layer: Entity<ModalLayer>,
    toast_layer: Entity<ToastLayer>,
    titlebar_item: Option<AnyView>,
    window_tabs_item: Option<AnyView>,
    titlebar_focus_handle: FocusHandle,
    region_focus_handles: RegionFocusHandles,
    notifications: Notifications,
    suppressed_notifications: HashSet<NotificationId>,
    /// Language server messages without actions already shown in this window, by server name, level
    /// and text. Servers such as oxlint resend the same config error on every file change, so showing
    /// it again after it was dismissed would bury the window in toasts while the agent edits.
    shown_language_server_messages: HashSet<(String, String, String)>,
    project: Entity<Project>,
    follower_states: HashMap<CollaboratorId, FollowerState>,
    last_leaders_by_pane: HashMap<WeakEntity<Pane>, CollaboratorId>,
    auto_watch: AutoWatch,
    window_edited: bool,
    last_window_title: Option<String>,
    /// The `(window_title_format, window_title_separator)` pair last applied to
    /// the window, used to skip title recomputation when unrelated settings
    /// change.
    last_window_title_settings: Option<(String, String)>,
    dirty_items: HashMap<EntityId, Subscription>,
    active_call: Option<(GlobalAnyActiveCall, Vec<Subscription>)>,
    leader_updates_tx: mpsc::UnboundedSender<(PeerId, proto::UpdateFollowers)>,
    database_id: Option<WorkspaceId>,
    app_state: Arc<AppState>,
    dispatching_keystrokes: Rc<RefCell<DispatchingKeystrokes>>,
    _subscriptions: Vec<Subscription>,
    _apply_leader_updates: Task<Result<()>>,
    _observe_current_user: Task<Result<()>>,
    _schedule_serialize_workspace: Option<Task<()>>,
    _serialize_workspace_task: Option<Task<()>>,
    worktree_trust_prompt_check: Option<Task<()>>,
    _schedule_serialize_ssh_paths: Option<Task<()>>,
    pane_history_timestamp: Arc<AtomicUsize>,
    bounds: Bounds<Pixels>,
    pub centered_layout: bool,
    bounds_save_task_queued: Option<Task<()>>,
    on_prompt_for_new_path: Option<PromptForNewPath>,
    on_prompt_for_open_path: Option<PromptForOpenPath>,
    terminal_provider: Option<Box<dyn TerminalProvider>>,
    debugger_provider: Option<Arc<dyn DebuggerProvider>>,
    serializable_items_tx: UnboundedSender<Box<dyn SerializableItemHandle>>,
    _items_serializer: Task<Result<()>>,
    session_id: Option<String>,
    scheduled_tasks: Vec<Task<()>>,
    last_open_dock_positions: Vec<DockPosition>,
    removing: bool,
    open_in_dev_container: bool,
    _dev_container_task: Option<Task<Result<()>>>,
    _panels_task: Option<Task<Result<()>>>,
    sidebar_focus_handle: Option<FocusHandle>,
    traffic_light_pane: Option<WeakEntity<Pane>>,
    multi_workspace: Option<WeakEntity<MultiWorkspace>>,
    /// Shared with the parent `MultiWorkspace` and any sibling workspaces: holds
    /// the id of the single workspace currently presented in this OS window.
    /// `MultiWorkspace` is the only writer; workspaces only read it to decide
    /// whether they may write the shared window's title and edited indicator. We
    /// use this instead of going through the `multi_workspace` field to avoid
    /// reading it as we might end up in a double lease otherwise.
    active_workspace_id: Option<Rc<Cell<EntityId>>>,
    active_worktree_creation: ActiveWorktreeCreation,
    deferred_save_items: Vec<Box<dyn WeakItemHandle>>,
    persisted_recent_navigation_history: Vec<PathBuf>,
    last_active_project_path: Option<ProjectPath>,
    restoring_workspace: Rc<Cell<bool>>,
    restoring_from: Rc<RefCell<Option<SerializedWorkspace>>>,
    keeps_saved_state_while_restoring: bool,
}

impl EventEmitter<Event> for Workspace {}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct ViewId {
    pub creator: CollaboratorId,
    pub id: u64,
}

pub struct FollowerState {
    center_pane: Entity<Pane>,
    dock_pane: Option<Entity<Pane>>,
    active_view_id: Option<ViewId>,
    items_by_leader_view_id: HashMap<ViewId, FollowerView>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoWatch {
    Off,
    Active { watched_peer: Option<PeerId> },
    Paused,
}

impl AutoWatch {
    pub fn enabled(&self) -> bool {
        matches!(self, AutoWatch::Active { .. } | AutoWatch::Paused)
    }
}

struct FollowerView {
    view: Box<dyn FollowableItemHandle>,
    location: Option<proto::PanelId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenMode {
    /// Open the workspace in a new window.
    NewWindow,
    /// Add to the window's multi workspace without activating it (used during deserialization).
    Add,
    /// Add to the window's multi workspace and activate it.
    #[default]
    Activate,
}

impl Workspace {
    pub fn new(
        workspace_id: Option<WorkspaceId>,
        project: Entity<Project>,
        app_state: Arc<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trusted_worktrees, |_, worktrees_store, e, cx| {
                if let TrustedWorktreesEvent::Trusted(..) = e {
                    // Do not persist auto trusted worktrees
                    if !ProjectSettings::get_global(cx).session.trust_all_worktrees {
                        worktrees_store.update(cx, |worktrees_store, cx| {
                            worktrees_store.schedule_serialization(
                                cx,
                                |new_trusted_worktrees, cx| {
                                    let timeout =
                                        cx.background_executor().timer(SERIALIZATION_THROTTLE_TIME);
                                    let db = WorkspaceDb::global(cx);
                                    cx.background_spawn(async move {
                                        timeout.await;
                                        db.save_trusted_worktrees(new_trusted_worktrees)
                                            .await
                                            .log_err();
                                    })
                                },
                            )
                        });
                    }
                }
            })
            .detach();

            cx.observe_global::<SettingsStore>(|_, cx| {
                if ProjectSettings::get_global(cx).session.trust_all_worktrees {
                    if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
                        trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                            trusted_worktrees.auto_trust_all(cx);
                        })
                    }
                }
            })
            .detach();
        }

        cx.subscribe_in(&project, window, move |this, _, event, window, cx| {
            match event {
                project::Event::RemoteIdChanged(_) => {
                    this.update_window_title(window, cx);
                }

                project::Event::CollaboratorLeft(peer_id) => {
                    this.collaborator_left(*peer_id, window, cx);
                }

                &project::Event::WorktreeRemoved(_) => {
                    this.update_window_title(window, cx);
                    this.serialize_workspace(window, cx);
                    this.update_history(cx);
                }

                &project::Event::WorktreeAdded(id) => {
                    this.update_window_title(window, cx);
                    if this
                        .project()
                        .read(cx)
                        .worktree_for_id(id, cx)
                        .is_some_and(|wt| wt.read(cx).is_visible())
                    {
                        this.serialize_workspace(window, cx);
                        this.update_history(cx);
                    }
                }
                project::Event::WorktreeUpdatedEntries(worktree_id, changes) => {
                    this.remove_deleted_navigation_history(*worktree_id, changes, cx);
                    this.update_window_title(window, cx);
                    this.serialize_workspace(window, cx);
                }

                project::Event::EntryRenamed {
                    old_abs_path,
                    new_abs_path,
                    ..
                } => {
                    if this.rename_persisted_navigation_history_paths(old_abs_path, new_abs_path) {
                        this.serialize_workspace(window, cx);
                    }
                }

                project::Event::DisconnectedFromHost => {
                    this.update_window_edited(window, cx);
                    let leaders_to_unfollow =
                        this.follower_states.keys().copied().collect::<Vec<_>>();
                    for leader_id in leaders_to_unfollow {
                        this.unfollow(leader_id, window, cx);
                    }
                }

                project::Event::DisconnectedFromRemote {
                    server_not_running: _,
                } => {
                    this.update_window_edited(window, cx);
                }

                project::Event::Closed => {
                    window.remove_window();
                }

                project::Event::DeletedEntry(_, entry_id) => {
                    for pane in this.panes.iter() {
                        pane.update(cx, |pane, cx| {
                            pane.handle_deleted_project_item(*entry_id, window, cx)
                        });
                    }
                }

                project::Event::Toast {
                    notification_id,
                    message,
                    link,
                } => this.show_notification(
                    NotificationId::named(notification_id.clone()),
                    cx,
                    |cx| {
                        let mut notification = MessageNotification::new(message.clone(), cx);
                        if let Some(link) = link {
                            notification = notification
                                .more_info_message(link.label)
                                .more_info_url(link.url);
                        }

                        cx.new(|_| notification)
                    },
                ),

                project::Event::HideToast { notification_id } => {
                    this.dismiss_notification(&NotificationId::named(notification_id.clone()), cx)
                }

                project::Event::LanguageServerPrompt(request) => {
                    return this.show_language_server_prompt(request, cx);
                }

                project::Event::AgentLocationChanged => {
                    this.handle_agent_location_changed(window, cx)
                }

                _ => {}
            }
            cx.notify()
        })
        .detach();

        cx.subscribe_in(
            &project.read(cx).breakpoint_store(),
            window,
            |workspace, _, event, window, cx| match event {
                BreakpointStoreEvent::BreakpointsUpdated(_, _)
                | BreakpointStoreEvent::BreakpointsCleared(_) => {
                    workspace.serialize_workspace(window, cx);
                }
                BreakpointStoreEvent::SetDebugLine | BreakpointStoreEvent::ClearDebugLines => {}
            },
        )
        .detach();
        if let Some(toolchain_store) = project.read(cx).toolchain_store() {
            cx.subscribe_in(
                &toolchain_store,
                window,
                |workspace, _, event, window, cx| match event {
                    ToolchainStoreEvent::CustomToolchainsModified => {
                        workspace.serialize_workspace(window, cx);
                    }
                    _ => {}
                },
            )
            .detach();
        }

        cx.on_focus_lost(window, |this, window, cx| {
            let focus_handle = window
                .focus_lost_restore_target(cx)
                .unwrap_or_else(|| this.fallback_focus_handle(window, cx));
            window.focus(&focus_handle, cx);
        })
        .detach();

        let weak_handle = cx.entity().downgrade();
        let pane_history_timestamp = Arc::new(AtomicUsize::new(0));

        let center_pane = cx.new(|cx| {
            let mut center_pane = Pane::new(
                weak_handle.clone(),
                project.clone(),
                pane_history_timestamp.clone(),
                None,
                NewFile.boxed_clone(),
                true,
                window,
                cx,
            );
            center_pane.set_can_split(Some(Arc::new(|_, _, _, _| true)));
            center_pane.set_should_display_welcome_page(true);
            center_pane
        });
        cx.subscribe_in(&center_pane, window, Self::handle_pane_event)
            .detach();

        window.focus(&center_pane.focus_handle(cx), cx);

        cx.emit(Event::PaneAdded(center_pane.clone()));

        let any_window_handle = window.window_handle();
        app_state.workspace_store.update(cx, |store, _| {
            store
                .workspaces
                .insert((any_window_handle, weak_handle.clone()));
        });

        let mut current_user = app_state.user_store.read(cx).watch_current_user();
        let mut connection_status = app_state.client.status();
        let _observe_current_user = cx.spawn_in(window, async move |this, cx| {
            current_user.next().await;
            connection_status.next().await;
            let mut stream =
                Stream::map(current_user, drop).merge(Stream::map(connection_status, drop));

            while stream.recv().await.is_some() {
                this.update(cx, |_, cx| cx.notify())?;
            }
            anyhow::Ok(())
        });

        // All leader updates are enqueued and then processed in a single task, so
        // that each asynchronous operation can be run in order.
        let (leader_updates_tx, mut leader_updates_rx) =
            mpsc::unbounded::<(PeerId, proto::UpdateFollowers)>();
        let _apply_leader_updates = cx.spawn_in(window, async move |this, cx| {
            while let Some((leader_id, update)) = leader_updates_rx.next().await {
                Self::process_leader_update(&this, leader_id, update, cx)
                    .await
                    .log_err();
            }

            Ok(())
        });

        cx.emit(Event::WorkspaceCreated(weak_handle.clone()));
        let modal_layer = cx.new(|_| ModalLayer::new());
        let toast_layer = cx.new(|_| ToastLayer::new());
        cx.subscribe(
            &modal_layer,
            |_, _, _: &modal_layer::ModalOpenedEvent, cx| {
                cx.emit(Event::ModalOpened);
            },
        )
        .detach();

        let left_dock = Dock::new(DockPosition::Left, modal_layer.clone(), window, cx);
        let bottom_dock = Dock::new(DockPosition::Bottom, modal_layer.clone(), window, cx);
        let devices_dock = Dock::new(DockPosition::Devices, modal_layer.clone(), window, cx);
        let right_dock = Dock::new(DockPosition::Right, modal_layer.clone(), window, cx);
        let left_dock_buttons = cx.new(|cx| PanelButtons::new(left_dock.clone(), cx));
        let bottom_dock_buttons = cx.new(|cx| PanelButtons::new(bottom_dock.clone(), cx));
        let devices_dock_buttons = cx.new(|cx| PanelButtons::new(devices_dock.clone(), cx));
        let right_dock_buttons = cx.new(|cx| PanelButtons::new(right_dock.clone(), cx));
        let multi_workspace = window
            .root::<MultiWorkspace>()
            .flatten()
            .map(|mw| mw.downgrade());
        let status_bar = cx.new(|cx| {
            let mut status_bar = StatusBar::new(&center_pane, multi_workspace.clone(), window, cx);
            status_bar.add_left_item(left_dock_buttons, window, cx);
            status_bar.add_right_item(devices_dock_buttons, window, cx);
            status_bar.add_right_item(right_dock_buttons, window, cx);
            status_bar.add_right_item(bottom_dock_buttons, window, cx);
            status_bar
        });

        let session_id = app_state.session.read(cx).id().to_owned();

        let mut active_call = None;
        if let Some(call) = GlobalAnyActiveCall::try_global(cx).cloned() {
            let subscriptions =
                vec![
                    call.0
                        .subscribe(window, cx, Box::new(Self::on_active_call_event)),
                ];
            active_call = Some((call, subscriptions));
        }

        let (serializable_items_tx, serializable_items_rx) =
            mpsc::unbounded::<Box<dyn SerializableItemHandle>>();
        let _items_serializer = cx.spawn_in(window, async move |this, cx| {
            Self::serialize_items(&this, serializable_items_rx, cx).await
        });

        let subscriptions = vec![
            cx.observe_window_activation(window, Self::on_window_activation_changed),
            cx.observe_global_in::<SettingsStore>(window, |this, window, cx| {
                // Settings can only affect the title through these two values,
                // so skip the recomputation when they are unchanged.
                let settings = WorkspaceSettings::get_global(cx);
                let title_settings = (
                    settings.window_title_format.as_str(),
                    settings.window_title_separator.as_str(),
                );
                let last_title_settings = this
                    .last_window_title_settings
                    .as_ref()
                    .map(|(format, separator)| (format.as_str(), separator.as_str()));
                if last_title_settings != Some(title_settings) {
                    this.update_window_title(window, cx);
                }
            }),
            cx.subscribe_in(
                &project.read(cx).git_store().clone(),
                window,
                |this, _, event, window, cx| match event {
                    GitStoreEvent::ActiveRepositoryChanged(_)
                    | GitStoreEvent::RepositoryUpdated(
                        _,
                        RepositoryEvent::HeadChanged | RepositoryEvent::BranchListChanged,
                        true,
                    ) => {
                        if this.window_title_needs_branch(cx) {
                            this.update_window_title(window, cx);
                        }
                    }
                    _ => {}
                },
            ),
            cx.observe_window_bounds(window, move |this, window, cx| {
                if !window.is_window_active() {
                    return;
                }
                if this.bounds_save_task_queued.is_some() {
                    return;
                }
                this.bounds_save_task_queued = Some(cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(100))
                        .await;
                    this.update_in(cx, |this, window, cx| {
                        this.save_window_bounds(window, cx).detach();
                        this.bounds_save_task_queued.take();
                    })
                    .ok();
                }));
                cx.notify();
            }),
            cx.observe_window_appearance(window, |_, window, cx| {
                let window_appearance = window.appearance();

                *SystemAppearance::global_mut(cx) = SystemAppearance(window_appearance.into());

                theme_settings::reload_theme(cx);
                theme_settings::reload_icon_theme(cx);
            }),
            cx.on_release({
                let weak_handle = weak_handle.clone();
                move |this, cx| {
                    this.app_state.workspace_store.update(cx, move |store, _| {
                        store.workspaces.retain(|(_, weak)| weak != &weak_handle);
                    })
                }
            }),
        ];

        cx.defer_in(window, move |this, window, cx| {
            this.update_window_title(window, cx);
            this.show_initial_notifications(cx);
        });

        let center = PaneGroup::new(center_pane.clone());

        Workspace {
            weak_self: weak_handle.clone(),
            zoomed: None,
            zoomed_position: None,
            maximized_pane: None,
            previous_dock_drag_coordinates: None,
            center,
            panes: vec![center_pane.clone()],
            panes_by_item: Default::default(),
            active_pane: center_pane.clone(),
            last_active_center_pane: Some(center_pane.downgrade()),
            last_active_view_id: None,
            status_bar,
            modal_layer,
            toast_layer,
            titlebar_item: None,
            traffic_light_pane: None,
            window_tabs_item: None,
            titlebar_focus_handle: cx.focus_handle(),
            region_focus_handles: RegionFocusHandles::new(cx),
            notifications: Notifications::default(),
            suppressed_notifications: HashSet::default(),
            shown_language_server_messages: HashSet::default(),
            left_dock,
            bottom_dock,
            devices_dock,
            right_dock,
            panels: Vec::new(),
            panels_by_type: TypeIdHashMap::default(),
            panel_items_by_panel: HashMap::default(),
            pending_panel_tabs: Vec::new(),
            active_scene: None,
            docks_before_scene: None,
            mode: WorkspaceMode::default(),
            mode_chosen: false,
            central_view: None,
            center_edge_drop: None,
            _panels_task: None,
            project: project.clone(),
            follower_states: Default::default(),
            last_leaders_by_pane: Default::default(),
            auto_watch: AutoWatch::Off,
            dispatching_keystrokes: Default::default(),
            window_edited: false,
            last_window_title: None,
            last_window_title_settings: None,
            dirty_items: Default::default(),
            active_call,
            database_id: workspace_id,
            app_state,
            _observe_current_user,
            _apply_leader_updates,
            _schedule_serialize_workspace: None,
            _serialize_workspace_task: None,
            worktree_trust_prompt_check: None,
            _schedule_serialize_ssh_paths: None,
            leader_updates_tx,
            _subscriptions: subscriptions,
            pane_history_timestamp,
            workspace_actions: Default::default(),
            // This data will be incorrect, but it will be overwritten by the time it needs to be used.
            bounds: Default::default(),
            centered_layout: false,
            bounds_save_task_queued: None,
            on_prompt_for_new_path: None,
            on_prompt_for_open_path: None,
            terminal_provider: None,
            debugger_provider: None,
            serializable_items_tx,
            _items_serializer,
            session_id: Some(session_id),

            scheduled_tasks: Vec::new(),
            last_open_dock_positions: Vec::new(),
            removing: false,
            sidebar_focus_handle: None,
            multi_workspace,
            active_workspace_id: None,
            active_worktree_creation: ActiveWorktreeCreation::default(),
            open_in_dev_container: false,
            _dev_container_task: None,
            deferred_save_items: Vec::new(),
            persisted_recent_navigation_history: Vec::new(),
            last_active_project_path: None,
            restoring_workspace: Rc::new(Cell::new(false)),
            restoring_from: Rc::default(),
            keeps_saved_state_while_restoring: false,
        }
    }

    pub fn new_local(
        abs_paths: Vec<PathBuf>,
        app_state: Arc<AppState>,
        requesting_window: Option<WindowHandle<MultiWorkspace>>,
        env: Option<HashMap<String, String>>,
        init: Option<Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + Send>>,
        open_mode: OpenMode,
        cx: &mut App,
    ) -> Task<anyhow::Result<OpenResult>> {
        #[cfg(target_os = "windows")]
        let wsl_path = abs_paths
            .iter()
            .find_map(|path| util::paths::WslPath::from_path(path));
        let project_handle = Project::local(
            app_state.client.clone(),
            app_state.node_runtime.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            env,
            Default::default(),
            cx,
        );

        let db = WorkspaceDb::global(cx);
        let kvp = db::kvp::KeyValueStore::global(cx);
        cx.spawn(async move |cx| {
            let mut paths_to_open = Vec::with_capacity(abs_paths.len());
            for path in abs_paths.into_iter() {
                if let Some(canonical) = app_state.fs.canonicalize(&path).await.ok() {
                    paths_to_open.push(canonical)
                } else {
                    paths_to_open.push(path)
                }
            }

            let serialized_workspace = db.workspace_for_roots(paths_to_open.as_slice());

            if let Some(paths) = serialized_workspace.as_ref().map(|ws| &ws.paths) {
                paths_to_open = paths.ordered_paths().cloned().collect();
            }

            // Get project paths for all of the abs_paths
            let mut project_paths: Vec<(PathBuf, Option<ProjectPath>)> =
                Vec::with_capacity(paths_to_open.len());

            for path in paths_to_open.into_iter() {
                if let Some((_, project_entry)) = cx
                    .update(|cx| {
                        Workspace::project_path_for_path(project_handle.clone(), &path, true, cx)
                    })
                    .await
                    .log_err()
                {
                    project_paths.push((path, Some(project_entry)));
                } else {
                    project_paths.push((path, None));
                }
            }

            let workspace_id = if let Some(serialized_workspace) = serialized_workspace.as_ref() {
                serialized_workspace.id
            } else {
                db.next_id().await.unwrap_or_else(|_| Default::default())
            };

            let toolchains = db.toolchains(workspace_id).await?;

            for (toolchain, worktree_path, path) in toolchains {
                let toolchain_path = PathBuf::from(toolchain.path.to_string());
                let Some(worktree_id) = project_handle.read_with(cx, |this, cx| {
                    this.find_worktree(&worktree_path, cx)
                        .and_then(|(worktree, rel_path)| {
                            if rel_path.is_empty() {
                                Some(worktree.read(cx).id())
                            } else {
                                None
                            }
                        })
                }) else {
                    // We did not find a worktree with a given path, but that's whatever.
                    continue;
                };
                if !app_state.fs.is_file(toolchain_path.as_path()).await {
                    continue;
                }

                project_handle
                    .update(cx, |this, cx| {
                        this.activate_toolchain(ProjectPath { worktree_id, path }, toolchain, cx)
                    })
                    .await;
            }
            if let Some(workspace) = serialized_workspace.as_ref() {
                project_handle.update(cx, |this, cx| {
                    for (scope, toolchains) in &workspace.user_toolchains {
                        for toolchain in toolchains {
                            this.add_toolchain(toolchain.clone(), scope.clone(), cx);
                        }
                    }
                });
            }

            let window_to_replace = match open_mode {
                OpenMode::NewWindow => None,
                _ => requesting_window,
            };

            let (window, workspace): (WindowHandle<MultiWorkspace>, Entity<Workspace>) =
                if let Some(window) = window_to_replace {
                    let centered_layout = serialized_workspace
                        .as_ref()
                        .map(|w| w.centered_layout)
                        .unwrap_or(false);

                    let workspace = window.update(cx, |multi_workspace, window, cx| {
                        let workspace = cx.new(|cx| {
                            let mut workspace = Workspace::new(
                                Some(workspace_id),
                                project_handle.clone(),
                                app_state.clone(),
                                window,
                                cx,
                            );

                            workspace.centered_layout = centered_layout;

                            // Call init callback to add items before window renders
                            if let Some(init) = init {
                                init(&mut workspace, window, cx);
                            }

                            workspace
                        });
                        match open_mode {
                            OpenMode::Activate => {
                                multi_workspace.activate(workspace.clone(), None, window, cx);
                            }
                            OpenMode::Add => {
                                multi_workspace.add(workspace.clone(), &*window, cx);
                            }
                            OpenMode::NewWindow => {
                                unreachable!()
                            }
                        }
                        workspace
                    })?;
                    (window, workspace)
                } else {
                    let window_bounds_override = window_bounds_env_override();

                    let (window_bounds, display) = if let Some(bounds) = window_bounds_override {
                        (Some(WindowBounds::Windowed(bounds)), None)
                    } else if let Some(workspace) = serialized_workspace.as_ref()
                        && let Some(display) = workspace.display
                        && let Some(bounds) = workspace.window_bounds.as_ref()
                    {
                        // Reopening an existing workspace - restore its saved bounds
                        (Some(bounds.0), Some(display))
                    } else if let Some((display, bounds)) =
                        persistence::read_default_window_bounds(&kvp)
                    {
                        // New or empty workspace - use the last known window bounds
                        (Some(bounds), Some(display))
                    } else {
                        // New window - let GPUI's default_bounds() handle cascading
                        (None, None)
                    };

                    // Use the serialized workspace to construct the new window
                    let mut options = cx.update(|cx| (app_state.build_window_options)(display, cx));
                    options.window_bounds = window_bounds;
                    let centered_layout = serialized_workspace
                        .as_ref()
                        .map(|w| w.centered_layout)
                        .unwrap_or(false);
                    let window = cx.open_window(options, {
                        let app_state = app_state.clone();
                        let project_handle = project_handle.clone();
                        move |window, cx| {
                            let workspace = cx.new(|cx| {
                                let mut workspace = Workspace::new(
                                    Some(workspace_id),
                                    project_handle,
                                    app_state,
                                    window,
                                    cx,
                                );
                                workspace.centered_layout = centered_layout;

                                // Call init callback to add items before window renders
                                if let Some(init) = init {
                                    init(&mut workspace, window, cx);
                                }

                                workspace
                            });
                            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
                        }
                    })?;
                    let workspace =
                        window.update(cx, |multi_workspace: &mut MultiWorkspace, _, _cx| {
                            multi_workspace.workspace().clone()
                        })?;
                    (window, workspace)
                };

            notify_if_database_failed(window, cx);
            #[cfg(target_os = "windows")]
            if let Some(wsl_path) = wsl_path {
                workspace.update(cx, |workspace, cx| workspace.notify_wsl_path(wsl_path, cx));
            }
            // Check if this is an empty workspace (no paths to open)
            // An empty workspace is one where project_paths is empty
            let is_empty_workspace = project_paths.is_empty();
            // Check if serialized workspace has paths before it's moved
            let serialized_workspace_has_paths = serialized_workspace
                .as_ref()
                .map(|ws| !ws.paths.is_empty())
                .unwrap_or(false);

            let all_paths_resolved = project_paths.iter().all(|(_, path)| path.is_some());
            let opened_items = window
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |workspace: &mut Workspace, cx| {
                        open_items(workspace, serialized_workspace, project_paths, window, cx)
                    })
                })?
                .await
                .unwrap_or_default();

            if all_paths_resolved
                && !opened_items.is_empty()
                && opened_items.iter().all(Option::is_none)
                && let Ok(task) = window.update(cx, |_, window, cx| {
                    workspace.update(cx, |workspace, cx| workspace.open_readme(window, cx))
                })
            {
                task.await;
            }

            // Restore default dock state for empty workspaces
            // Only restore if:
            // 1. This is an empty workspace (no paths), AND
            // 2. The serialized workspace either doesn't exist or has no paths
            if is_empty_workspace && !serialized_workspace_has_paths {
                if let Some(default_docks) = persistence::read_default_dock_state(&kvp) {
                    window
                        .update(cx, |_, window, cx| {
                            workspace.update(cx, |workspace, cx| {
                                for (dock, serialized_dock) in [
                                    (&workspace.right_dock, &default_docks.right),
                                    (&workspace.left_dock, &default_docks.left),
                                    (&workspace.bottom_dock, &default_docks.bottom),
                                ] {
                                    dock.update(cx, |dock, cx| {
                                        dock.restore_serialized_state(
                                            serialized_dock.clone(),
                                            window,
                                            cx,
                                        );
                                    });
                                }
                                cx.notify();
                            });
                        })
                        .log_err();
                }
            }

            window
                .update(cx, |_, _window, cx| {
                    workspace.update(cx, |this: &mut Workspace, cx| {
                        this.update_history(cx);
                    });
                })
                .log_err();

            if open_mode == OpenMode::NewWindow || open_mode == OpenMode::Activate {
                window
                    .update(cx, |_, window, _cx| {
                        window.activate_window();
                    })
                    .log_err();
            }

            // Auto-show the security modal if the project has restricted worktrees
            window
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        workspace.show_worktree_trust_security_modal(false, window, cx);
                    });
                })
                .log_err();

            Ok(OpenResult {
                window,
                workspace,
                opened_items,
            })
        })
    }

    pub fn project_group_key(&self, cx: &App) -> ProjectGroupKey {
        self.project.read(cx).project_group_key(cx)
    }

    pub fn weak_handle(&self) -> WeakEntity<Self> {
        self.weak_self.clone()
    }

    pub fn left_dock(&self) -> &Entity<Dock> {
        &self.left_dock
    }

    pub fn bottom_dock(&self) -> &Entity<Dock> {
        &self.bottom_dock
    }

    pub fn set_bottom_dock_layout(
        &mut self,
        layout: BottomDockLayout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fs = self.project().read(cx).fs();
        settings::update_settings_file(fs.clone(), cx, move |content, _cx| {
            content.workspace.bottom_dock_layout = Some(layout);
        });

        cx.notify();
        self.serialize_workspace(window, cx);
    }

    pub fn devices_dock(&self) -> &Entity<Dock> {
        &self.devices_dock
    }

    pub fn right_dock(&self) -> &Entity<Dock> {
        &self.right_dock
    }

    pub fn all_docks(&self) -> [&Entity<Dock>; 4] {
        [
            &self.left_dock,
            &self.bottom_dock,
            &self.devices_dock,
            &self.right_dock,
        ]
    }

    pub fn capture_dock_state(&self, _window: &Window, cx: &App) -> DockStructure {
        let left_dock = self.left_dock.read(cx);
        let left_visible = left_dock.is_open();
        let left_active_panel = left_dock
            .active_panel()
            .map(|panel| panel.persistent_name().to_string());
        // `zoomed_position` is kept in sync with individual panel zoom state
        // by the dock code in `Dock::new` and `Dock::add_panel`.
        let left_dock_zoom = self.zoomed_position == Some(DockPosition::Left);

        let right_dock = self.right_dock.read(cx);
        let right_visible = right_dock.is_open();
        let right_active_panel = right_dock
            .active_panel()
            .map(|panel| panel.persistent_name().to_string());
        let right_dock_zoom = self.zoomed_position == Some(DockPosition::Right);

        let bottom_dock = self.bottom_dock.read(cx);
        let bottom_visible = bottom_dock.is_open();
        let bottom_active_panel = bottom_dock
            .active_panel()
            .map(|panel| panel.persistent_name().to_string());
        let bottom_dock_zoom = self.zoomed_position == Some(DockPosition::Bottom);

        DockStructure {
            left: DockData {
                visible: left_visible,
                active_panel: left_active_panel,
                zoom: left_dock_zoom,
            },
            right: DockData {
                visible: right_visible,
                active_panel: right_active_panel,
                zoom: right_dock_zoom,
            },
            bottom: DockData {
                visible: bottom_visible,
                active_panel: bottom_active_panel,
                zoom: bottom_dock_zoom,
            },
        }
    }

    pub fn set_dock_structure(
        &self,
        docks: DockStructure,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for (dock, data) in [
            (&self.left_dock, docks.left),
            (&self.bottom_dock, docks.bottom),
            (&self.right_dock, docks.right),
        ] {
            dock.update(cx, |dock, cx| {
                dock.restore_serialized_state(data, window, cx);
            });
        }
    }

    pub fn finish_dock_restoration(&self, cx: &mut App) {
        for dock in [&self.left_dock, &self.bottom_dock, &self.right_dock] {
            dock.update(cx, |dock, _| {
                dock.finish_restoration();
            });
        }
    }

    /// Returns which dock currently has focus, or `None` if focus is in the
    /// center pane or elsewhere. Does NOT fall back to any global state.
    pub fn focused_dock_position(&self, window: &Window, cx: &App) -> Option<DockPosition> {
        [
            (DockPosition::Left, &self.left_dock),
            (DockPosition::Bottom, &self.bottom_dock),
            (DockPosition::Devices, &self.devices_dock),
            (DockPosition::Right, &self.right_dock),
        ]
        .into_iter()
        .find(|(_, dock)| {
            dock.read(cx).is_open() && dock.focus_handle(cx).contains_focused(window, cx)
        })
        .map(|(position, _)| position)
    }

    pub fn active_worktree_creation(&self) -> &ActiveWorktreeCreation {
        &self.active_worktree_creation
    }

    pub fn set_active_worktree_creation(
        &mut self,
        label: Option<SharedString>,
        is_switch: bool,
        cx: &mut Context<Self>,
    ) {
        self.active_worktree_creation.label = label;
        self.active_worktree_creation.is_switch = is_switch;
        cx.emit(Event::WorktreeCreationChanged);
        cx.notify();
    }

    /// Captures the current workspace state for restoring after a worktree switch.
    /// This includes dock layout, open file paths, and the active file path.
    pub fn capture_state_for_worktree_switch(
        &self,
        window: &Window,
        fallback_focused_dock: Option<DockPosition>,
        cx: &App,
    ) -> PreviousWorkspaceState {
        let dock_structure = self.capture_dock_state(window, cx);
        let open_file_paths = self.open_item_abs_paths(cx);
        let active_file_path = self
            .active_item(cx)
            .and_then(|item| item.project_path(cx))
            .and_then(|pp| self.project().read(cx).absolute_path(&pp, cx));

        let focused_dock = self
            .focused_dock_position(window, cx)
            .or(fallback_focused_dock);

        PreviousWorkspaceState {
            dock_structure,
            open_file_paths,
            active_file_path,
            focused_dock,
        }
    }

    pub fn open_item_abs_paths(&self, cx: &App) -> Vec<PathBuf> {
        self.items(cx)
            .filter_map(|item| {
                let project_path = item.project_path(cx)?;
                self.project.read(cx).absolute_path(&project_path, cx)
            })
            .collect()
    }

    pub fn dock_at_position(&self, position: DockPosition) -> &Entity<Dock> {
        match position {
            DockPosition::Left => &self.left_dock,
            DockPosition::Bottom => &self.bottom_dock,
            DockPosition::Devices => &self.devices_dock,
            DockPosition::Right => &self.right_dock,
        }
    }

    pub fn panel_size_state<T: Panel>(&self, cx: &App) -> Option<dock::PanelSizeState> {
        self.all_docks().into_iter().find_map(|dock| {
            let dock = dock.read(cx);
            let panel = dock.panel::<T>()?;
            dock.stored_panel_size_state(&panel)
        })
    }

    pub fn persisted_panel_size_state(
        &self,
        panel_key: &'static str,
        cx: &App,
    ) -> Option<dock::PanelSizeState> {
        dock::Dock::load_persisted_size_state(self, panel_key, cx)
    }

    pub fn persist_panel_size_state(
        &self,
        panel_key: &str,
        size_state: dock::PanelSizeState,
        cx: &mut App,
    ) {
        let Some(workspace_id) = self
            .database_id()
            .map(|id| i64::from(id).to_string())
            .or(self.session_id())
        else {
            return;
        };

        let kvp = db::kvp::KeyValueStore::global(cx);
        let panel_key = panel_key.to_string();
        cx.background_spawn(async move {
            let scope = kvp.scoped(dock::PANEL_SIZE_STATE_KEY);
            scope
                .write(
                    format!("{workspace_id}:{panel_key}"),
                    serde_json::to_string(&size_state)?,
                )
                .await
        })
        .detach_and_log_err(cx);
    }

    pub fn set_panel_size_state<T: Panel>(
        &mut self,
        size_state: dock::PanelSizeState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(panel) = self.panel::<T>(cx) else {
            return false;
        };

        let dock = self.dock_at_position(panel.position(window, cx));
        let did_set = dock.update(cx, |dock, cx| {
            dock.set_panel_size_state(&panel, size_state, cx)
        });

        if did_set {
            self.persist_panel_size_state(T::panel_key(), size_state, cx);
        }

        did_set
    }

    pub fn toggle_dock_panel_flexible_size(
        &self,
        dock: &Entity<Dock>,
        panel: &dyn PanelHandle,
        window: &mut Window,
        cx: &mut App,
    ) {
        let position = dock.read(cx).position();
        let current_size = self.dock_size(&dock.read(cx), window, cx);
        let current_flex =
            current_size.and_then(|size| self.dock_flex_for_size(position, size, window, cx));
        dock.update(cx, |dock, cx| {
            dock.toggle_panel_flexible_size(panel, current_size, current_flex, window, cx);
        });
    }

    fn dock_size(&self, dock: &Dock, window: &Window, cx: &App) -> Option<Pixels> {
        let panel = dock.active_panel()?;
        let size_state = dock
            .stored_panel_size_state(panel.as_ref())
            .unwrap_or_default();
        let position = dock.position();

        let use_flex = dock::panel_uses_flexible_width(position, panel.as_ref(), window, cx);

        if use_flex && let Some(flex) = size_state.flex.or_else(|| self.default_dock_flex(position))
        {
            let workspace_width = self.bounds.size.width;
            if workspace_width <= Pixels::ZERO {
                return None;
            }
            let flex = flex.max(0.001);
            let center_column_count = self.center_full_height_column_count();
            let opposite = self.opposite_dock_panel_and_size_state(position, window, cx);
            if let Some(opposite_flex) = opposite.as_ref().and_then(|(_, s)| s.flex) {
                let total_flex = flex + center_column_count + opposite_flex;
                return Some((flex / total_flex * workspace_width).max(RESIZE_HANDLE_SIZE));
            } else {
                let opposite_fixed = opposite
                    .map(|(panel, s)| s.size.unwrap_or_else(|| panel.default_size(window, cx)))
                    .unwrap_or_default();
                let available = (workspace_width - opposite_fixed).max(RESIZE_HANDLE_SIZE);
                return Some(
                    (flex / (flex + center_column_count) * available).max(RESIZE_HANDLE_SIZE),
                );
            }
        }

        Some(
            size_state
                .size
                .unwrap_or_else(|| panel.default_size(window, cx)),
        )
    }

    pub fn dock_flex_for_size(
        &self,
        position: DockPosition,
        size: Pixels,
        window: &Window,
        cx: &App,
    ) -> Option<f32> {
        if position.axis() != Axis::Horizontal {
            return None;
        }

        let workspace_width = self.bounds.size.width;
        if workspace_width <= Pixels::ZERO {
            return None;
        }

        let center_column_count = self.center_full_height_column_count();
        let opposite = self.opposite_dock_panel_and_size_state(position, window, cx);
        if let Some(opposite_flex) = opposite.as_ref().and_then(|(_, s)| s.flex) {
            let size = size.clamp(px(0.), workspace_width - px(1.));
            Some((size * (center_column_count + opposite_flex) / (workspace_width - size)).max(0.0))
        } else {
            let opposite_width = opposite
                .map(|(panel, s)| s.size.unwrap_or_else(|| panel.default_size(window, cx)))
                .unwrap_or_default();
            let available = (workspace_width - opposite_width).max(RESIZE_HANDLE_SIZE);
            let remaining = (available - size).max(px(1.));
            Some((size * center_column_count / remaining).max(0.0))
        }
    }

    fn opposite_dock_panel_and_size_state(
        &self,
        position: DockPosition,
        window: &Window,
        cx: &App,
    ) -> Option<(Arc<dyn PanelHandle>, PanelSizeState)> {
        let opposite_position = match position {
            DockPosition::Left => DockPosition::Right,
            DockPosition::Right => DockPosition::Left,
            DockPosition::Bottom | DockPosition::Devices => return None,
        };

        let opposite_dock = self.dock_at_position(opposite_position).read(cx);
        let panel = opposite_dock.visible_panel()?;
        let mut size_state = opposite_dock
            .stored_panel_size_state(panel.as_ref())
            .unwrap_or_default();
        if size_state.flex.is_none()
            && dock::panel_uses_flexible_width(opposite_position, panel.as_ref(), window, cx)
        {
            size_state.flex = self.default_dock_flex(opposite_position);
        }
        Some((panel.clone(), size_state))
    }

    fn center_full_height_column_count(&self) -> f32 {
        self.center.full_height_column_count().max(1) as f32
    }

    pub fn default_dock_flex(&self, position: DockPosition) -> Option<f32> {
        if position.axis() != Axis::Horizontal {
            return None;
        }

        Some(1.0)
    }

    pub fn is_edited(&self) -> bool {
        self.window_edited
    }

    pub fn add_panel<T: Panel>(
        &mut self,
        panel: Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel_id = panel.panel_id();
        let type_id = TypeId::of::<T>();

        let focus_handle = panel.panel_focus_handle(cx);
        cx.on_focus_in(&focus_handle, window, Self::handle_panel_focused)
            .detach();

        let handle = Arc::new(panel.clone()) as Arc<dyn PanelHandle>;
        if !self.panels.iter().any(|panel| panel.panel_id() == panel_id) {
            self.panels.push(handle.clone());
            // Docks legitimately host more than one panel of a type (the same panel type
            // in two positions), so this indexes the first and never overwrites it —
            // otherwise `panel::<T>` and `panels` would disagree about which one is "the"
            // panel of that type.
            self.panels_by_type.entry(type_id).or_insert(handle.clone());
        }
        self.place_pending_panel_tabs(&handle, window, cx);

        // A panel that finishes loading after a layout was applied still belongs in the
        // slot that layout declared for it.
        if self.in_scene() {
            let kind = ContentKind::panel(handle.persistent_name());
            if self.existing_panel_item(handle.panel_id(), cx).is_none()
                && let Some(slot) = self.pane_for_kind(&kind, cx)
            {
                self.open_panel_in_pane(&handle, &slot, false, window, cx);
            }
        }

        let dock_position = panel.position(window, cx);
        let dock = self.dock_at_position(dock_position);
        let any_panel = panel.to_any();
        let persisted_size_state =
            self.persisted_panel_size_state(T::panel_key(), cx)
                .or_else(|| {
                    load_legacy_panel_size(T::panel_key(), dock_position, self, cx).map(|size| {
                        let state = dock::PanelSizeState {
                            size: Some(size),
                            flex: None,
                        };
                        self.persist_panel_size_state(T::panel_key(), state, cx);
                        state
                    })
                });

        dock.update(cx, |dock, cx| {
            let index = dock.add_panel(panel.clone(), self.weak_self.clone(), window, cx);
            if let Some(size_state) = persisted_size_state {
                dock.set_panel_size_state(&panel, size_state, cx);
            }
            index
        });

        cx.emit(Event::PanelAdded(any_panel));
    }

    pub fn remove_panel<T: Panel>(
        &mut self,
        panel: &Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel_id = panel.panel_id();
        // The tab has to go with the panel: left behind it would keep rendering the
        // removed entity, and a panel registered again later would never be shown.
        if let Some((pane, item)) = self.existing_panel_item(panel_id, cx) {
            pane.update(cx, |pane, cx| {
                pane.remove_item(item.item_id(), false, false, window, cx);
            });
        }
        self.panel_items_by_panel.remove(&panel_id);
        self.panels.retain(|panel| panel.panel_id() != panel_id);
        self.panels_by_type
            .retain(|_, panel| panel.panel_id() != panel_id);
        for dock in [
            &self.left_dock,
            &self.bottom_dock,
            &self.devices_dock,
            &self.right_dock,
        ] {
            dock.update(cx, |dock, cx| dock.remove_panel(panel, window, cx));
        }
    }

    pub fn status_bar(&self) -> &Entity<StatusBar> {
        &self.status_bar
    }

    pub fn set_sidebar_focus_handle(&mut self, handle: Option<FocusHandle>) {
        self.sidebar_focus_handle = handle;
    }

    pub fn status_bar_visible(&self, cx: &App) -> bool {
        StatusBarSettings::get_global(cx).show
    }

    pub fn multi_workspace(&self) -> Option<&WeakEntity<MultiWorkspace>> {
        self.multi_workspace.as_ref()
    }

    pub fn set_multi_workspace(
        &mut self,
        multi_workspace: WeakEntity<MultiWorkspace>,
        active_workspace_id: Rc<Cell<EntityId>>,
        cx: &mut App,
    ) {
        self.status_bar.update(cx, |status_bar, cx| {
            status_bar.set_multi_workspace(multi_workspace.clone(), cx);
        });
        self.multi_workspace = Some(multi_workspace);
        self.active_workspace_id = Some(active_workspace_id);
    }

    pub fn app_state(&self) -> &Arc<AppState> {
        &self.app_state
    }

    pub fn is_restoring(&self) -> bool {
        self.restoring_workspace.get()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_restoring_workspace(&mut self, restoring: bool) {
        self.restoring_workspace.set(restoring);
    }

    pub fn set_panels_task(&mut self, task: Task<Result<()>>) {
        self._panels_task = Some(task);
    }

    pub fn take_panels_task(&mut self) -> Option<Task<Result<()>>> {
        self._panels_task.take()
    }

    pub fn user_store(&self) -> &Entity<UserStore> {
        &self.app_state.user_store
    }

    pub fn project(&self) -> &Entity<Project> {
        &self.project
    }

    pub fn path_style(&self, cx: &App) -> PathStyle {
        self.project.read(cx).path_style(cx)
    }

    pub fn recently_activated_items(&self, cx: &App) -> HashMap<EntityId, usize> {
        let mut history: HashMap<EntityId, usize> = HashMap::default();

        for pane_handle in &self.panes {
            let pane = pane_handle.read(cx);

            for entry in pane.activation_history() {
                history.insert(
                    entry.entity_id,
                    history
                        .get(&entry.entity_id)
                        .cloned()
                        .unwrap_or(0)
                        .max(entry.timestamp),
                );
            }
        }

        history
    }

    pub fn recent_active_item_by_type<T: 'static>(&self, cx: &App) -> Option<Entity<T>> {
        let mut recent_item: Option<Entity<T>> = None;
        let mut recent_timestamp = 0;
        for pane_handle in &self.panes {
            let pane = pane_handle.read(cx);
            let item_map: HashMap<EntityId, &Box<dyn ItemHandle>> =
                pane.items().map(|item| (item.item_id(), item)).collect();
            for entry in pane.activation_history() {
                if entry.timestamp > recent_timestamp
                    && let Some(&item) = item_map.get(&entry.entity_id)
                    && let Some(typed_item) = item.act_as::<T>(cx)
                {
                    recent_timestamp = entry.timestamp;
                    recent_item = Some(typed_item);
                }
            }
        }
        recent_item
    }

    pub fn recent_navigation_history_iter(
        &self,
        cx: &App,
    ) -> impl Iterator<Item = (ProjectPath, Option<PathBuf>)> + use<> {
        let mut abs_paths_opened: HashMap<PathBuf, HashSet<ProjectPath>> = HashMap::default();
        let mut history: HashMap<ProjectPath, (Option<PathBuf>, usize)> = HashMap::default();

        for pane in &self.panes {
            let pane = pane.read(cx);

            pane.nav_history()
                .for_each_entry(cx, &mut |entry, (project_path, fs_path)| {
                    if let Some(fs_path) = &fs_path {
                        abs_paths_opened
                            .entry(fs_path.clone())
                            .or_default()
                            .insert(project_path.clone());
                    }
                    let timestamp = entry.timestamp;
                    match history.entry(project_path) {
                        hash_map::Entry::Occupied(mut entry) => {
                            let (_, old_timestamp) = entry.get();
                            if &timestamp > old_timestamp {
                                entry.insert((fs_path, timestamp));
                            }
                        }
                        hash_map::Entry::Vacant(entry) => {
                            entry.insert((fs_path, timestamp));
                        }
                    }
                });

            if let Some(item) = pane.active_item()
                && let Some(project_path) = item.project_path(cx)
            {
                let fs_path = self.project.read(cx).absolute_path(&project_path, cx);

                if let Some(fs_path) = &fs_path {
                    abs_paths_opened
                        .entry(fs_path.clone())
                        .or_default()
                        .insert(project_path.clone());
                }

                history.insert(project_path, (fs_path, usize::MAX));
            }
        }

        let mut recent_history = history
            .into_iter()
            .sorted_by_key(|(_, (_, order))| *order)
            .map(|(project_path, (fs_path, _))| (project_path, fs_path))
            .rev()
            .filter(move |(history_path, abs_path)| {
                let latest_project_path_opened = abs_path
                    .as_ref()
                    .and_then(|abs_path| abs_paths_opened.get(abs_path))
                    .and_then(|project_paths| {
                        project_paths
                            .iter()
                            .max_by(|b1, b2| b1.worktree_id.cmp(&b2.worktree_id))
                    });

                latest_project_path_opened.is_none_or(|path| path == history_path)
            })
            .collect::<Vec<_>>();

        let mut seen_paths = recent_history
            .iter()
            .map(|(project_path, _)| project_path.clone())
            .collect::<HashSet<_>>();
        let project = self.project.read(cx);
        for abs_path in &self.persisted_recent_navigation_history {
            let Some(project_path) = project.project_path_for_absolute_path(abs_path, cx) else {
                continue;
            };
            if seen_paths.insert(project_path.clone()) {
                recent_history.push((project_path, Some(abs_path.clone())));
            }
        }

        recent_history.retain(|(path, _)| !self.is_deleted_history_path(path, cx));
        recent_history.into_iter()
    }

    pub fn recent_navigation_history(
        &self,
        limit: Option<usize>,
        cx: &App,
    ) -> Vec<(ProjectPath, Option<PathBuf>)> {
        self.recent_navigation_history_iter(cx)
            .take(limit.unwrap_or(usize::MAX))
            .collect()
    }

    pub fn clear_navigation_history(&mut self, window: &mut Window, cx: &mut Context<Workspace>) {
        for pane in &self.panes {
            pane.update(cx, |pane, cx| pane.nav_history_mut().clear(cx));
        }
        self.persisted_recent_navigation_history.clear();
        self.last_active_project_path = None;
        self.serialize_workspace(window, cx);
    }

    fn is_deleted_history_path(&self, path: &ProjectPath, cx: &App) -> bool {
        let project = self.project.read(cx);
        project.get_open_buffer(path, cx).is_some_and(|buffer| {
            buffer
                .read(cx)
                .file()
                .is_some_and(|file| file.disk_state().is_deleted())
        }) && project
            .worktree_for_id(path.worktree_id, cx)
            .is_some_and(|worktree| {
                Self::history_path_is_removed(worktree.read(cx), &path.path, cx)
            })
    }

    fn history_path_is_removed(worktree: &Worktree, path: &RelPath, cx: &App) -> bool {
        let settings = WorktreeSettings::get(
            Some(SettingsLocation {
                worktree_id: worktree.id(),
                path: RelPath::empty(),
            }),
            cx,
        );
        worktree.entry_for_path(path).is_none()
            && !settings.is_path_excluded(path)
            && !path
                .ancestors()
                .skip(1)
                .find_map(|ancestor| worktree.entry_for_path(ancestor))
                .is_some_and(|entry| entry.kind.is_unloaded())
    }

    fn remove_deleted_navigation_history(
        &mut self,
        worktree_id: WorktreeId,
        changes: &UpdatedEntriesSet,
        cx: &mut Context<Self>,
    ) {
        let project = self.project.read(cx);
        let Some(worktree) = project.worktree_for_id(worktree_id, cx) else {
            return;
        };
        let worktree = worktree.read(cx);
        let removed_paths = changes
            .iter()
            .filter(|(path, entry_id, change)| {
                *change == PathChange::Removed
                    && worktree.entry_for_id(*entry_id).is_none()
                    && Self::history_path_is_removed(worktree, path, cx)
            })
            .map(|(path, _, _)| path.clone())
            .collect::<HashSet<_>>();
        if removed_paths.is_empty() {
            return;
        }

        let (paths, absolute_paths): (HashSet<_>, HashSet<_>) =
            self.recent_navigation_history_iter(cx)
                .chain(self.persisted_recent_navigation_history.iter().filter_map(
                    |absolute_path| {
                        let path = project.project_path_for_absolute_path(absolute_path, cx)?;
                        Some((path, Some(absolute_path.clone())))
                    },
                ))
                .filter(|(path, _)| {
                    path.worktree_id == worktree_id
                        && path
                            .path
                            .ancestors()
                            .any(|ancestor| removed_paths.contains(ancestor))
                        && worktree.entry_for_path(&path.path).is_none()
                })
                .filter_map(|(path, _)| {
                    let absolute_path = project.absolute_path(&path, cx)?;
                    Some((path, absolute_path))
                })
                .unzip();

        if paths.is_empty() {
            return;
        }
        self.persisted_recent_navigation_history
            .retain(|path| !absolute_paths.contains(path));
        for pane in &self.panes {
            pane.update(cx, |pane, cx| {
                pane.remove_navigation_history_paths(&paths, cx)
            });
        }
        if self
            .last_active_project_path
            .as_ref()
            .is_some_and(|path| paths.contains(path))
        {
            self.last_active_project_path = None;
        }
        cx.notify();
    }

    fn rename_persisted_navigation_history_paths(
        &mut self,
        old_path: &Path,
        new_path: &Path,
    ) -> bool {
        let mut changed = false;
        for path in &mut self.persisted_recent_navigation_history {
            let Ok(suffix) = path.strip_prefix(old_path) else {
                continue;
            };
            let renamed_path = new_path.join(suffix);
            if *path != renamed_path {
                *path = renamed_path;
                changed = true;
            }
        }

        if changed {
            let mut seen_paths = HashSet::default();
            self.persisted_recent_navigation_history
                .retain(|path| seen_paths.insert(path.clone()));
        }
        changed
    }

    fn remember_navigation_history_path(&mut self, project_path: &ProjectPath, cx: &App) -> bool {
        if self.restoring_workspace.get() {
            return false;
        }
        let Some(absolute_path) = self.project.read(cx).absolute_path(project_path, cx) else {
            return false;
        };

        self.last_active_project_path = Some(project_path.clone());

        if self.persisted_recent_navigation_history.first() == Some(&absolute_path) {
            return false;
        }

        self.persisted_recent_navigation_history
            .retain(|path| path != &absolute_path);
        self.persisted_recent_navigation_history
            .insert(0, absolute_path);
        self.persisted_recent_navigation_history
            .truncate(MAX_RECENT_SELECTIONS);
        true
    }

    fn navigate_history(
        &mut self,
        pane: WeakEntity<Pane>,
        mode: NavigationMode,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Task<Result<()>> {
        self.navigate_history_impl(
            pane,
            mode,
            window,
            &mut |history, cx| history.pop(mode, cx),
            cx,
        )
    }

    fn navigate_tag_history(
        &mut self,
        pane: WeakEntity<Pane>,
        mode: TagNavigationMode,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Task<Result<()>> {
        self.navigate_history_impl(
            pane,
            NavigationMode::Normal,
            window,
            &mut |history, _cx| history.pop_tag(mode),
            cx,
        )
    }

    fn navigate_history_impl(
        &mut self,
        pane: WeakEntity<Pane>,
        mode: NavigationMode,
        window: &mut Window,
        cb: &mut dyn FnMut(&mut NavHistory, &mut App) -> Option<NavigationEntry>,
        cx: &mut Context<Workspace>,
    ) -> Task<Result<()>> {
        let to_load = if let Some(pane) = pane.upgrade() {
            pane.update(cx, |pane, cx| {
                window.focus(&pane.focus_handle(cx), cx);
                loop {
                    // Retrieve the weak item handle from the history.
                    let entry = cb(pane.nav_history_mut(), cx)?;

                    // If the item is still present in this pane, then activate it.
                    if let Some(index) = entry
                        .item
                        .upgrade()
                        .and_then(|v| pane.index_for_item(v.as_ref()))
                    {
                        let prev_active_item_index = pane.active_item_index();
                        pane.nav_history_mut().set_mode(mode);
                        pane.activate_item(index, true, true, window, cx);
                        pane.nav_history_mut().set_mode(NavigationMode::Normal);

                        let mut navigated = prev_active_item_index != pane.active_item_index();
                        if let Some(data) = entry.data {
                            navigated |= pane.active_item()?.navigate(data, window, cx);
                        }

                        if navigated {
                            break None;
                        }
                    } else {
                        // If the item is no longer present in this pane, then retrieve its
                        // path info in order to reopen it.
                        if let Some((project_path, abs_path)) =
                            pane.nav_history().path_for_item(entry.item.id())
                        {
                            break Some((project_path, abs_path, entry));
                        }
                    }
                }
            })
        } else {
            None
        };

        if let Some((project_path, abs_path, entry)) = to_load {
            // If the item was no longer present, then load it again from its previous path, first try the local path
            let open_by_project_path = self.load_path(project_path.clone(), window, cx);

            cx.spawn_in(window, async move  |workspace, cx| {
                let open_by_project_path = open_by_project_path.await;
                let mut navigated = false;
                match open_by_project_path
                    .with_context(|| format!("Navigating to {project_path:?}"))
                {
                    Ok((project_entry_id, build_item)) => {
                        let prev_active_item_id = pane.update(cx, |pane, _| {
                            pane.nav_history_mut().set_mode(mode);
                            pane.active_item().map(|p| p.item_id())
                        })?;

                        pane.update_in(cx, |pane, window, cx| {
                            let item = pane.open_item(
                                project_entry_id,
                                project_path,
                                true,
                                entry.is_preview,
                                true,
                                None,
                                window, cx,
                                build_item,
                            );
                            navigated |= Some(item.item_id()) != prev_active_item_id;
                            pane.nav_history_mut().set_mode(NavigationMode::Normal);
                            if let Some(data) = entry.data {
                                navigated |= item.navigate(data, window, cx);
                            }
                        })?;
                    }
                    Err(open_by_project_path_e) => {
                        // Fall back to opening by abs path, in case an external file was opened and closed,
                        // and its worktree is now dropped
                        if let Some(abs_path) = abs_path {
                            let prev_active_item_id = pane.update(cx, |pane, _| {
                                pane.nav_history_mut().set_mode(mode);
                                pane.active_item().map(|p| p.item_id())
                            })?;
                            let open_by_abs_path = workspace.update_in(cx, |workspace, window, cx| {
                                workspace.open_abs_path(abs_path.clone(), OpenOptions { visible: Some(OpenVisible::None), ..Default::default() }, window, cx)
                            })?;
                            match open_by_abs_path
                                .await
                                .with_context(|| format!("Navigating to {abs_path:?}"))
                            {
                                Ok(item) => {
                                    pane.update_in(cx, |pane, window, cx| {
                                        navigated |= Some(item.item_id()) != prev_active_item_id;
                                        pane.nav_history_mut().set_mode(NavigationMode::Normal);
                                        if let Some(data) = entry.data {
                                            navigated |= item.navigate(data, window, cx);
                                        }
                                    })?;
                                }
                                Err(open_by_abs_path_e) => {
                                    log::error!("Failed to navigate history: {open_by_project_path_e:#} and {open_by_abs_path_e:#}");
                                }
                            }
                        }
                    }
                }

                if !navigated {
                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            Self::navigate_history(workspace, pane, mode, window, cx)
                        })?
                        .await?;
                }

                Ok(())
            })
        } else {
            Task::ready(Ok(()))
        }
    }

    pub fn go_back(
        &mut self,
        pane: WeakEntity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Task<Result<()>> {
        self.navigate_history(pane, NavigationMode::GoingBack, window, cx)
    }

    pub fn go_forward(
        &mut self,
        pane: WeakEntity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Task<Result<()>> {
        self.navigate_history(pane, NavigationMode::GoingForward, window, cx)
    }

    pub fn reopen_closed_item(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Task<Result<()>> {
        self.navigate_history(
            self.active_pane().downgrade(),
            NavigationMode::ReopeningClosedItem,
            window,
            cx,
        )
    }

    pub fn client(&self) -> &Arc<Client> {
        &self.app_state.client
    }

    pub fn set_titlebar_item(&mut self, item: AnyView, _: &mut Window, cx: &mut Context<Self>) {
        self.titlebar_item = Some(item);
        cx.notify();
    }

    pub fn clear_titlebar_item(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.titlebar_item.take().is_some() {
            if self.titlebar_focus_handle.contains_focused(window, cx) {
                window.focus(&self.fallback_focus_handle(window, cx), cx);
            }
            cx.notify();
        }
    }

    pub fn set_window_tabs_item(&mut self, item: AnyView, cx: &mut Context<Self>) {
        self.window_tabs_item = Some(item);
        cx.notify();
    }

    pub fn set_prompt_for_new_path(&mut self, prompt: PromptForNewPath) {
        self.on_prompt_for_new_path = Some(prompt)
    }

    pub fn set_prompt_for_open_path(&mut self, prompt: PromptForOpenPath) {
        self.on_prompt_for_open_path = Some(prompt)
    }

    pub fn set_terminal_provider(&mut self, provider: impl TerminalProvider + 'static) {
        self.terminal_provider = Some(Box::new(provider));
    }

    pub fn set_debugger_provider(&mut self, provider: impl DebuggerProvider + 'static) {
        self.debugger_provider = Some(Arc::new(provider));
    }

    pub fn set_open_in_dev_container(&mut self, value: bool) {
        self.open_in_dev_container = value;
    }

    pub fn open_in_dev_container(&self) -> bool {
        self.open_in_dev_container
    }

    pub fn set_dev_container_task(&mut self, task: Task<Result<()>>) {
        self._dev_container_task = Some(task);
    }

    pub fn debugger_provider(&self) -> Option<Arc<dyn DebuggerProvider>> {
        self.debugger_provider.clone()
    }

    pub fn prompt_for_open_path(
        &mut self,
        mut path_prompt_options: PathPromptOptions,
        lister: DirectoryLister,
        mode: OpenPathPromptMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<Option<OpenPathPromptResult>> {
        // TODO: If `on_prompt_for_open_path` is set, we should always use it
        // rather than gating on `use_system_path_prompts`. This would let tests
        // inject a mock without also having to disable the setting.
        if !lister.is_local(cx) || !WorkspaceSettings::get_global(cx).use_system_path_prompts {
            let prompt = self.on_prompt_for_open_path.take().unwrap();
            let rx = prompt(self, lister, mode, window, cx);
            self.on_prompt_for_open_path = Some(prompt);
            rx
        } else {
            let (tx, rx) = oneshot::channel();
            if path_prompt_options.prompt.is_none() {
                path_prompt_options.prompt = match mode {
                    OpenPathPromptMode::SelectPath => None,
                    OpenPathPromptMode::CurrentWindow => Some("Open in This Window"),
                    OpenPathPromptMode::NewWindow => Some("Open in New Window"),
                }
                .map(SharedString::from);
            }
            let abs_path = cx.prompt_for_paths(path_prompt_options);

            cx.spawn_in(window, async move |workspace, cx| {
                let Ok(result) = abs_path.await else {
                    return Ok(());
                };

                match result {
                    Ok(result) => {
                        tx.send(result.map(|paths| OpenPathPromptResult {
                            paths,
                            open_in_new_window: mode == OpenPathPromptMode::NewWindow,
                        }))
                        .ok();
                    }
                    Err(err) => {
                        let rx = workspace.update_in(cx, |workspace, window, cx| {
                            workspace
                                .show_error(workspace_error::PortalError::new(err.to_string()), cx);
                            let prompt = workspace.on_prompt_for_open_path.take().unwrap();
                            let rx = prompt(workspace, lister, mode, window, cx);
                            workspace.on_prompt_for_open_path = Some(prompt);
                            rx
                        })?;
                        if let Ok(path) = rx.await {
                            tx.send(path).ok();
                        }
                    }
                };
                anyhow::Ok(())
            })
            .detach();

            rx
        }
    }

    pub fn prompt_for_new_path(
        &mut self,
        lister: DirectoryLister,
        suggested_name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<Option<Vec<PathBuf>>> {
        if self.project.read(cx).is_via_collab()
            || self.project.read(cx).is_via_remote_server()
            || !WorkspaceSettings::get_global(cx).use_system_path_prompts
        {
            let prompt = self.on_prompt_for_new_path.take().unwrap();
            let rx = prompt(self, lister, suggested_name, window, cx);
            self.on_prompt_for_new_path = Some(prompt);
            return rx;
        }

        let (tx, rx) = oneshot::channel();
        cx.spawn_in(window, async move |workspace, cx| {
            let abs_path = workspace.update(cx, |workspace, cx| {
                let relative_to = workspace
                    .most_recent_active_path(cx)
                    .and_then(|p| p.parent().map(|p| p.to_path_buf()))
                    .or_else(|| {
                        let project = workspace.project.read(cx);
                        project.visible_worktrees(cx).find_map(|worktree| {
                            Some(worktree.read(cx).as_local()?.abs_path().to_path_buf())
                        })
                    })
                    .or_else(std::env::home_dir)
                    .unwrap_or_else(|| PathBuf::from(""));
                cx.prompt_for_new_path(&relative_to, suggested_name.as_deref())
            })?;
            let abs_path = match abs_path.await? {
                Ok(path) => path,
                Err(err) => {
                    let rx = workspace.update_in(cx, |workspace, window, cx| {
                        workspace
                            .show_error(workspace_error::PortalError::new(err.to_string()), cx);

                        let prompt = workspace.on_prompt_for_new_path.take().unwrap();
                        let rx = prompt(workspace, lister, suggested_name, window, cx);
                        workspace.on_prompt_for_new_path = Some(prompt);
                        rx
                    })?;
                    if let Ok(path) = rx.await {
                        tx.send(path).ok();
                    }
                    return anyhow::Ok(());
                }
            };

            tx.send(abs_path.map(|path| vec![path])).ok();
            anyhow::Ok(())
        })
        .detach();

        rx
    }

    pub fn titlebar_item(&self) -> Option<AnyView> {
        self.titlebar_item.clone()
    }

    /// Call the given callback with a workspace whose project is local or remote via WSL (allowing host access).
    ///
    /// If the given workspace has a local project, then it will be passed
    /// to the callback. Otherwise, a new empty window will be created.
    pub fn with_local_workspace<T, F>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        callback: F,
    ) -> Task<Result<T>>
    where
        T: 'static,
        F: 'static + FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) -> T,
    {
        if self.project.read(cx).is_local() {
            Task::ready(Ok(callback(self, window, cx)))
        } else {
            let env = self.project.read(cx).cli_environment(cx);
            let task = Self::new_local(
                Vec::new(),
                self.app_state.clone(),
                None,
                env,
                None,
                OpenMode::Activate,
                cx,
            );
            cx.spawn_in(window, async move |_vh, cx| {
                let OpenResult {
                    window: multi_workspace_window,
                    ..
                } = task.await?;
                multi_workspace_window.update(cx, |multi_workspace, window, cx| {
                    let workspace = multi_workspace.workspace().clone();
                    workspace.update(cx, |workspace, cx| callback(workspace, window, cx))
                })
            })
        }
    }

    /// Call the given callback with a workspace whose project is local or remote via WSL (allowing host access).
    ///
    /// If the given workspace has a local project, then it will be passed
    /// to the callback. Otherwise, a new empty window will be created.
    pub fn with_local_or_wsl_workspace<T, F>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        callback: F,
    ) -> Task<Result<T>>
    where
        T: 'static,
        F: 'static + FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) -> T,
    {
        let project = self.project.read(cx);
        if project.is_local() || project.is_via_wsl_with_host_interop(cx) {
            Task::ready(Ok(callback(self, window, cx)))
        } else {
            let env = self.project.read(cx).cli_environment(cx);
            let task = Self::new_local(
                Vec::new(),
                self.app_state.clone(),
                None,
                env,
                None,
                OpenMode::Activate,
                cx,
            );
            cx.spawn_in(window, async move |_vh, cx| {
                let OpenResult {
                    window: multi_workspace_window,
                    ..
                } = task.await?;
                multi_workspace_window.update(cx, |multi_workspace, window, cx| {
                    let workspace = multi_workspace.workspace().clone();
                    workspace.update(cx, |workspace, cx| callback(workspace, window, cx))
                })
            })
        }
    }

    pub fn worktrees<'a>(&self, cx: &'a App) -> impl 'a + Iterator<Item = Entity<Worktree>> {
        self.project.read(cx).worktrees(cx)
    }

    pub fn visible_worktrees<'a>(
        &self,
        cx: &'a App,
    ) -> impl 'a + Iterator<Item = Entity<Worktree>> {
        self.project.read(cx).visible_worktrees(cx)
    }

    pub fn worktree_scans_complete(&self, cx: &App) -> impl Future<Output = ()> + 'static + use<> {
        let futures = self
            .worktrees(cx)
            .filter_map(|worktree| worktree.read(cx).as_local())
            .map(|worktree| worktree.scan_complete())
            .collect::<Vec<_>>();
        async move {
            for future in futures {
                future.await;
            }
        }
    }

    pub fn close_global(cx: &mut App) {
        cx.defer(|cx| {
            cx.windows().iter().find(|window| {
                window
                    .update(cx, |_, window, _| {
                        if window.is_window_active() {
                            //This can only get called when the window's project connection has been lost
                            //so we don't need to prompt the user for anything and instead just close the window
                            window.remove_window();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false)
            });
        });
    }

    pub fn move_focused_panel_to_next_position(
        &mut self,
        _: &MoveFocusedPanelToNextPosition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let docks = self.all_docks();
        let active_dock = docks
            .into_iter()
            .find(|dock| dock.focus_handle(cx).contains_focused(window, cx));

        if let Some(dock) = active_dock {
            dock.update(cx, |dock, cx| {
                let active_panel = dock
                    .active_panel()
                    .filter(|panel| panel.panel_focus_handle(cx).contains_focused(window, cx));

                if let Some(panel) = active_panel {
                    panel.move_to_next_position(window, cx);
                }
            })
        }
    }

    pub fn prepare_to_close(
        &mut self,
        close_intent: CloseIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<bool>> {
        let active_call = self.active_global_call();

        cx.spawn_in(window, async move |this, cx| {
            this.update(cx, |this, _| {
                if close_intent == CloseIntent::CloseWindow {
                    this.removing = true;
                }
            })?;

            let workspace_count = cx.update(|_window, cx| {
                cx.windows()
                    .iter()
                    .filter(|window| window.downcast::<MultiWorkspace>().is_some())
                    .count()
            })?;

            let (remaining_workspaces, closing_last_window_quits) = cx.update(|window, cx| {
                let current_window = window.window_handle();
                let remaining_workspaces =
                    cx.windows()
                        .into_iter()
                        .filter(|window| *window != current_window)
                        .filter_map(|window| window.downcast::<MultiWorkspace>())
                        .filter_map(|multi_workspace| {
                            multi_workspace.read(cx).ok().map(|multi_workspace| {
                                multi_workspace.workspace().read(cx).removing
                            })
                        })
                        .filter(|removing| !removing)
                        .count();

                (remaining_workspaces, closing_last_window_quits_app(cx))
            })?;

            let save_last_workspace = close_intent != CloseIntent::ReplaceWindow
                && remaining_workspaces == 0
                && closing_last_window_quits;

            if let Some(active_call) = active_call
                && workspace_count == 1
                && cx
                    .update(|_window, cx| active_call.0.is_in_room(cx))
                    .unwrap_or(false)
            {
                if close_intent == CloseIntent::CloseWindow {
                    this.update(cx, |_, cx| cx.emit(Event::Activate))?;
                    let answer = cx.update(|window, cx| {
                        window.prompt(
                            PromptLevel::Warning,
                            "Do you want to leave the current call?",
                            None,
                            &["Close window and hang up", "Cancel"],
                            cx,
                        )
                    })?;

                    if answer.await.log_err() == Some(1) {
                        return anyhow::Ok(false);
                    } else {
                        if let Ok(task) = cx.update(|_window, cx| active_call.0.hang_up(cx)) {
                            task.await.log_err();
                        }
                    }
                }
                if close_intent == CloseIntent::ReplaceWindow {
                    _ = cx.update(|_window, cx| {
                        let multi_workspace = cx
                            .windows()
                            .iter()
                            .filter_map(|window| window.downcast::<MultiWorkspace>())
                            .next()
                            .unwrap();
                        let project = multi_workspace
                            .read(cx)?
                            .workspace()
                            .read(cx)
                            .project
                            .clone();
                        if project.read(cx).is_shared() {
                            active_call.0.unshare_project(project, cx)?;
                        }
                        Ok::<_, anyhow::Error>(())
                    });
                }
            }

            // Hot-exit silently writes dirty buffers to the DB; only allow it
            // if the workspace will be reachable again, either via session
            // restore or by reopening its folder paths. Otherwise prompt, so
            // we don't orphan the buffers.
            let allow_hot_exit_serialization = close_intent == CloseIntent::Quit
                || save_last_workspace
                || this
                    .read_with(cx, |workspace, cx| {
                        workspace
                            .project
                            .read(cx)
                            .visible_worktrees(cx)
                            .next()
                            .is_some()
                    })
                    .unwrap_or(false);
            let save_result = this
                .update_in(cx, |this, window, cx| {
                    this.save_all_internal(
                        SaveIntent::Close,
                        allow_hot_exit_serialization,
                        window,
                        cx,
                    )
                })?
                .await;

            // If we're not quitting, but closing, we remove the workspace from
            // the current session.
            if close_intent != CloseIntent::Quit
                && !save_last_workspace
                && save_result.as_ref().is_ok_and(|&res| res)
            {
                this.update_in(cx, |this, window, cx| this.remove_from_session(window, cx))?
                    .await;
            }

            save_result
        })
    }

    fn save_all(&mut self, action: &SaveAll, window: &mut Window, cx: &mut Context<Self>) {
        self.save_all_internal(
            action.save_intent.unwrap_or(SaveIntent::SaveAll),
            true,
            window,
            cx,
        )
        .detach_and_log_err(cx);
    }

    fn send_keystrokes(
        &mut self,
        action: &SendKeystrokes,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keystrokes: Vec<Keystroke> = action
            .0
            .split(' ')
            .flat_map(|k| Keystroke::parse_with_os(k, cx.platform_info().os).log_err())
            .map(|k| {
                cx.keyboard_mapper()
                    .map_key_equivalent(k, false)
                    .inner()
                    .clone()
            })
            .collect();
        let _ = self.send_keystrokes_impl(keystrokes, window, cx);
    }

    pub fn send_keystrokes_impl(
        &mut self,
        keystrokes: Vec<Keystroke>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Shared<Task<()>> {
        let mut state = self.dispatching_keystrokes.borrow_mut();
        if !state.dispatched.insert(keystrokes.clone()) {
            cx.propagate();
            return state.task.clone().unwrap();
        }

        state.queue.extend(keystrokes);

        let keystrokes = self.dispatching_keystrokes.clone();
        if state.task.is_none() {
            state.task = Some(
                window
                    .spawn(cx, async move |cx| {
                        // limit to 100 keystrokes to avoid infinite recursion.
                        for _ in 0..100 {
                            let keystroke = {
                                let mut state = keystrokes.borrow_mut();
                                let Some(keystroke) = state.queue.pop_front() else {
                                    state.dispatched.clear();
                                    state.task.take();
                                    return;
                                };
                                keystroke
                            };
                            let focus_changed = cx
                                .update(|window, cx| {
                                    let focused = window.focused(cx);
                                    window.dispatch_keystroke(keystroke.clone(), cx);
                                    if window.focused(cx) != focused {
                                        // dispatch_keystroke may cause the focus to change.
                                        // draw's side effect is to schedule the FocusChanged events in the current flush effect cycle
                                        // And we need that to happen before the next keystroke to keep vim mode happy...
                                        // (Note that the tests always do this implicitly, so you must manually test with something like:
                                        //   "bindings": { "g z": ["workspace::SendKeystrokes", ": j <enter> u"]}
                                        // )
                                        window.draw(cx).clear(cx);
                                        return true;
                                    }
                                    false
                                })
                                .unwrap_or(false);

                            if focus_changed {
                                futures_lite::future::yield_now().await;
                            }
                        }

                        *keystrokes.borrow_mut() = Default::default();
                        log::error!("over 100 keystrokes passed to send_keystrokes");
                    })
                    .shared(),
            );
        }
        state.task.clone().unwrap()
    }

    fn save_all_internal(
        &mut self,
        mut save_intent: SaveIntent,
        allow_hot_exit_serialization: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<bool>> {
        if self.project.read(cx).is_disconnected(cx) {
            return Task::ready(Ok(true));
        }
        let dirty_items = self
            .panes
            .iter()
            .flat_map(|pane| {
                pane.read(cx).items().filter_map(|item| {
                    if item.is_dirty(cx) {
                        item.tab_content_text(0, cx);
                        Some((pane.clone(), item.boxed_clone()))
                    } else {
                        None
                    }
                })
            })
            .collect::<Vec<_>>();

        let project = self.project.clone();
        cx.spawn_in(window, async move |workspace, cx| {
            let dirty_items = if save_intent == SaveIntent::Close && !dirty_items.is_empty() {
                let mut serialize_tasks = Vec::new();
                let mut remaining_dirty_items = Vec::new();
                if allow_hot_exit_serialization {
                    workspace.update(cx, |workspace, cx| {
                        for (pane, item) in dirty_items {
                            if let Some(task) = item
                                .to_serializable_item_handle(cx)
                                .and_then(|handle| handle.serialize(workspace, true, cx))
                            {
                                serialize_tasks.push((pane, item, task));
                            } else {
                                remaining_dirty_items.push((pane, item));
                            }
                        }
                    })?;

                    for (pane, item, task) in serialize_tasks {
                        if task.await.log_err().is_none() {
                            remaining_dirty_items.push((pane, item));
                        }
                    }
                } else {
                    remaining_dirty_items = dirty_items;
                }

                if !remaining_dirty_items.is_empty() {
                    workspace.update(cx, |_, cx| cx.emit(Event::Activate))?;
                }

                if remaining_dirty_items.len() > 1 {
                    let answer = workspace.update_in(cx, |_, window, cx| {
                        cx.emit(Event::Activate);
                        let detail = Pane::file_names_for_prompt(
                            &mut remaining_dirty_items.iter().map(|(_, handle)| handle),
                            cx,
                        );
                        window.prompt(
                            PromptLevel::Warning,
                            "Do you want to save all changes in the following files?",
                            Some(&detail),
                            &["Save all", "Discard all", "Cancel"],
                            cx,
                        )
                    })?;
                    match answer.await.log_err() {
                        Some(0) => save_intent = SaveIntent::SaveAll,
                        Some(1) => save_intent = SaveIntent::Skip,
                        Some(2) => return Ok(false),
                        _ => {}
                    }
                }

                remaining_dirty_items
            } else {
                dirty_items
            };

            for (pane, item) in dirty_items {
                let (singleton, project_entry_ids) = cx.update(|_, cx| {
                    (
                        item.buffer_kind(cx) == ItemBufferKind::Singleton,
                        item.project_entry_ids(cx),
                    )
                })?;
                if (singleton || !project_entry_ids.is_empty())
                    && !Pane::save_item(project.clone(), pane, &*item, save_intent, cx).await?
                {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }

    pub fn open_workspace_for_paths(
        &mut self,
        // replace_current_window: bool,
        mut open_mode: OpenMode,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Workspace>>> {
        let requesting_window = window.window_handle().downcast::<MultiWorkspace>();
        let is_remote = self.project.read(cx).is_via_collab();
        let has_worktree = self.project.read(cx).worktrees(cx).next().is_some();
        let has_dirty_items = self.items(cx).any(|item| item.is_dirty(cx));

        let workspace_is_empty = !is_remote && !has_worktree && !has_dirty_items;
        if workspace_is_empty {
            open_mode = OpenMode::Activate;
        }

        let app_state = self.app_state.clone();

        cx.spawn(async move |_, cx| {
            let OpenResult { workspace, .. } = cx
                .update(|cx| {
                    open_paths(
                        &paths,
                        app_state,
                        OpenOptions {
                            requesting_window,
                            open_mode,
                            workspace_matching: if open_mode == OpenMode::NewWindow {
                                WorkspaceMatching::None
                            } else {
                                WorkspaceMatching::default()
                            },
                            ..Default::default()
                        },
                        cx,
                    )
                })
                .await?;
            Ok(workspace)
        })
    }

    pub fn open_paths(
        &mut self,
        mut abs_paths: Vec<PathBuf>,
        options: OpenOptions,
        pane: Option<WeakEntity<Pane>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Vec<Option<anyhow::Result<Box<dyn ItemHandle>>>>> {
        #[cfg(target_os = "windows")]
        if self.project.read(cx).is_local()
            && let Some(wsl_path) = abs_paths
                .iter()
                .find_map(|path| util::paths::WslPath::from_path(path))
        {
            self.notify_wsl_path(wsl_path, cx);
        }
        let fs = self.app_state.fs.clone();

        let caller_ordered_abs_paths = abs_paths.clone();
        let mut caller_indices = (0..abs_paths.len()).collect::<Vec<_>>();
        caller_indices.sort_by(|left, right| abs_paths.get(*left).cmp(&abs_paths.get(*right)));

        // Sort the paths to ensure we add worktrees for parents before their children.
        abs_paths.sort_unstable();
        cx.spawn_in(window, async move |workspace, cx| {
            let mut tasks = Vec::with_capacity(abs_paths.len());

            for abs_path in &abs_paths {
                let visible = match options.visible.as_ref().unwrap_or(&OpenVisible::None) {
                    OpenVisible::All => Some(true),
                    OpenVisible::None => Some(false),
                    OpenVisible::OnlyFiles => match fs.metadata(abs_path).await.log_err() {
                        Some(Some(metadata)) => Some(!metadata.is_dir),
                        Some(None) => Some(true),
                        None => None,
                    },
                    OpenVisible::OnlyDirectories => match fs.metadata(abs_path).await.log_err() {
                        Some(Some(metadata)) => Some(metadata.is_dir),
                        Some(None) => Some(false),
                        None => None,
                    },
                };
                let project_path = match visible {
                    Some(visible) => match workspace
                        .update(cx, |workspace, cx| {
                            Workspace::project_path_for_path(
                                workspace.project.clone(),
                                abs_path,
                                visible,
                                cx,
                            )
                        })
                        .ok()
                    {
                        Some(project_path) => project_path.await.log_err(),
                        None => None,
                    },
                    None => None,
                };

                let workspace = workspace.clone();
                let abs_path: Arc<Path> = SanitizedPath::new(&abs_path).as_path().into();
                let fs = fs.clone();
                let pane = pane.clone();
                let task = cx.spawn(async move |cx| {
                    let (worktree, project_path) = project_path?;
                    let (entry_is_directory, worktree_is_local) =
                        worktree.read_with(cx, |worktree, _| {
                            let entry = if project_path.path.as_unix_str().is_empty() {
                                worktree.root_entry()
                            } else {
                                worktree.entry_for_path(&project_path.path)
                            };
                            (entry.map(|entry| entry.is_dir()), worktree.is_local())
                        });
                    let is_directory = match entry_is_directory {
                        Some(is_directory) => is_directory,
                        None if worktree_is_local => fs.is_dir(&abs_path).await,
                        None => false,
                    };

                    if is_directory {
                        // Opening a directory should not race to update the active entry.
                        // We'll select/reveal a deterministic final entry after all paths finish opening.
                        None
                    } else {
                        Some(
                            workspace
                                .update_in(cx, |workspace, window, cx| {
                                    workspace.open_path(
                                        project_path,
                                        pane,
                                        options.focus.unwrap_or(true),
                                        window,
                                        cx,
                                    )
                                })
                                .ok()?
                                .await,
                        )
                    }
                });
                tasks.push(task);
            }

            let results = futures::future::join_all(tasks).await;

            // Determine the winner using the fake/abstract FS metadata, not `Path::is_dir`.
            let mut winner: Option<(PathBuf, bool)> = None;
            for abs_path in caller_ordered_abs_paths.into_iter().rev() {
                if let Some(Some(metadata)) = fs.metadata(&abs_path).await.log_err() {
                    if !metadata.is_dir {
                        winner = Some((abs_path, false));
                        break;
                    }
                    if winner.is_none() {
                        winner = Some((abs_path, true));
                    }
                } else if winner.is_none() {
                    winner = Some((abs_path, false));
                }
            }

            // Compute the winner entry id on the foreground thread and emit once, after all
            // paths finish opening. This avoids races between concurrently-opening paths
            // (directories in particular) and makes the resulting project panel selection
            // deterministic.
            if let Some((winner_abs_path, winner_is_dir)) = winner {
                'emit_winner: {
                    let winner_abs_path: Arc<Path> =
                        SanitizedPath::new(&winner_abs_path).as_path().into();

                    let visible = match options.visible.as_ref().unwrap_or(&OpenVisible::None) {
                        OpenVisible::All => true,
                        OpenVisible::None => false,
                        OpenVisible::OnlyFiles => !winner_is_dir,
                        OpenVisible::OnlyDirectories => winner_is_dir,
                    };

                    let Some(worktree_task) = workspace
                        .update(cx, |workspace, cx| {
                            workspace.project.update(cx, |project, cx| {
                                project.find_or_create_worktree(
                                    winner_abs_path.as_ref(),
                                    visible,
                                    cx,
                                )
                            })
                        })
                        .ok()
                    else {
                        break 'emit_winner;
                    };

                    let Ok((worktree, _)) = worktree_task.await else {
                        break 'emit_winner;
                    };

                    let Ok(Some(entry_id)) = workspace.update(cx, |_, cx| {
                        let worktree = worktree.read(cx);
                        let worktree_abs_path = worktree.abs_path();
                        let entry = if winner_abs_path.as_ref() == worktree_abs_path.as_ref() {
                            worktree.root_entry()
                        } else {
                            winner_abs_path
                                .strip_prefix(worktree_abs_path.as_ref())
                                .ok()
                                .and_then(|relative_path| {
                                    let relative_path =
                                        RelPath::new(relative_path, PathStyle::local())
                                            .log_err()?;
                                    worktree.entry_for_path(&relative_path)
                                })
                        }?;
                        Some(entry.id)
                    }) else {
                        break 'emit_winner;
                    };

                    workspace
                        .update(cx, |workspace, cx| {
                            workspace.project.update(cx, |_, cx| {
                                cx.emit(project::Event::ActiveEntryChanged(Some(entry_id)));
                            });
                        })
                        .ok();
                }
            }

            let mut results_in_caller_order = (0..results.len()).map(|_| None).collect::<Vec<_>>();
            for (caller_index, result) in caller_indices.into_iter().zip(results) {
                if let Some(result_in_caller_order) = results_in_caller_order.get_mut(caller_index)
                {
                    *result_in_caller_order = result;
                }
            }
            results_in_caller_order
        })
    }

    pub fn open_resolved_path(
        &mut self,
        path: ResolvedPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<Box<dyn ItemHandle>>> {
        match path {
            ResolvedPath::ProjectPath { project_path, .. } => {
                self.open_path(project_path, None, true, window, cx)
            }
            ResolvedPath::AbsPath { path, .. } => self.open_abs_path(
                PathBuf::from(path),
                OpenOptions {
                    visible: Some(OpenVisible::None),
                    ..Default::default()
                },
                window,
                cx,
            ),
        }
    }

    pub fn absolute_path_of_worktree(
        &self,
        worktree_id: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Option<PathBuf> {
        self.project
            .read(cx)
            .worktree_for_id(worktree_id, cx)
            // TODO: use `abs_path` or `root_dir`
            .map(|wt| wt.read(cx).abs_path().as_ref().to_path_buf())
    }

    pub fn add_folder_to_project(
        &mut self,
        _: &AddFolderToProject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.project.read(cx);
        if project.is_via_collab() {
            self.show_error("You cannot add folders to someone else's project", cx);
            return;
        }
        let paths = self.prompt_for_open_path(
            PathPromptOptions {
                files: false,
                directories: true,
                multiple: true,
                prompt: None,
            },
            DirectoryLister::Project(self.project.clone()),
            OpenPathPromptMode::SelectPath,
            window,
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if let Some(result) = paths.await.log_err().flatten() {
                let results = this
                    .update_in(cx, |this, window, cx| {
                        this.open_paths(
                            result.paths,
                            OpenOptions {
                                visible: Some(OpenVisible::All),
                                ..Default::default()
                            },
                            None,
                            window,
                            cx,
                        )
                    })?
                    .await;
                for result in results.into_iter().flatten() {
                    result.log_err();
                }
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub fn project_path_for_path(
        project: Entity<Project>,
        abs_path: &Path,
        visible: bool,
        cx: &mut App,
    ) -> Task<Result<(Entity<Worktree>, ProjectPath)>> {
        let entry = project.update(cx, |project, cx| {
            project.find_or_create_worktree(abs_path, visible, cx)
        });
        cx.spawn(async move |cx| {
            let (worktree, path) = entry.await?;
            let worktree_id = worktree.read_with(cx, |t, _| t.id());
            Ok((worktree, ProjectPath { worktree_id, path }))
        })
    }

    pub fn items<'a>(&'a self, cx: &'a App) -> impl 'a + Iterator<Item = &'a Box<dyn ItemHandle>> {
        self.panes.iter().flat_map(|pane| pane.read(cx).items())
    }

    pub fn item_of_type<T: Item>(&self, cx: &App) -> Option<Entity<T>> {
        self.items_of_type(cx).max_by_key(|item| item.item_id())
    }

    pub fn items_of_type<'a, T: Item>(
        &'a self,
        cx: &'a App,
    ) -> impl 'a + Iterator<Item = Entity<T>> {
        self.panes
            .iter()
            .flat_map(|pane| pane.read(cx).items_of_type())
    }

    pub fn active_item(&self, cx: &App) -> Option<Box<dyn ItemHandle>> {
        self.active_pane().read(cx).active_item()
    }

    pub fn item_for_action(&self, window: &Window, cx: &App) -> Option<Box<dyn ItemHandle>> {
        self.items(cx)
            .find(|item| item.item_focus_handle(cx).contains_focused(window, cx))
            .map(|item| item.boxed_clone())
            .or_else(|| self.active_item(cx))
    }

    pub fn active_item_as<I: 'static>(&self, cx: &App) -> Option<Entity<I>> {
        let item = self.active_item(cx)?;
        // Prefer an exact downcast so that we return the active item itself when
        // its concrete type matches, preserving entity identity for callers that
        // compare `entity_id`s. Fall back to `act_as` so that wrapper items (e.g.
        // diff views) resolve to the inner view they expose.
        item.to_any_view()
            .downcast::<I>()
            .ok()
            .or_else(|| item.act_as::<I>(cx))
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.active_item(cx).and_then(|item| item.project_path(cx))
    }

    pub fn most_recent_active_path(&self, cx: &App) -> Option<PathBuf> {
        self.recent_navigation_history_iter(cx)
            .filter_map(|(path, abs_path)| {
                let worktree = self
                    .project
                    .read(cx)
                    .worktree_for_id(path.worktree_id, cx)?;
                if !worktree.read(cx).is_visible() {
                    return None;
                }
                let settings_location = SettingsLocation {
                    worktree_id: path.worktree_id,
                    path: &path.path,
                };
                if WorktreeSettings::get(Some(settings_location), cx).is_path_read_only(&path.path)
                {
                    return None;
                }
                abs_path
            })
            .next()
    }

    pub fn save_active_item(
        &mut self,
        save_intent: SaveIntent,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let project = self.project.clone();
        let pane = self.active_pane().clone();
        let item = pane.read(cx).active_item();

        window.spawn(cx, async move |cx| {
            if let Some(item) = item {
                Pane::save_item(project, pane, item.as_ref(), save_intent, cx)
                    .await
                    .map(|_| ())
            } else {
                Ok(())
            }
        })
    }

    pub fn close_inactive_items_and_panes(
        &mut self,
        action: &CloseInactiveTabsAndPanes,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(task) = self.close_all_internal(
            true,
            action.save_intent.unwrap_or(SaveIntent::Close),
            window,
            cx,
        ) {
            task.detach_and_log_err(cx)
        }
    }

    pub fn close_all_items_and_panes(
        &mut self,
        action: &CloseAllItemsAndPanes,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(task) = self.close_all_internal(
            false,
            action.save_intent.unwrap_or(SaveIntent::Close),
            window,
            cx,
        ) {
            task.detach_and_log_err(cx)
        }
    }

    /// Closes the active item, along with every other item for the same file,
    /// across all panes.
    ///
    /// Items are matched across panes by `single_file_project_path`, so only
    /// items that stand for a single file are closed together.
    /// Any other item, such as a multibuffer, whose project path is just the
    /// file under its cursor, is closed on its own in the active pane.
    pub fn close_item_in_all_panes(
        &mut self,
        action: &CloseItemInAllPanes,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(active_item) = self.active_pane().read(cx).active_item() else {
            return;
        };

        let save_intent = action.save_intent.unwrap_or(SaveIntent::Close);
        let close_pinned = action.close_pinned;

        if let Some(project_path) = active_item.single_file_project_path(cx) {
            self.close_items_with_project_path(
                &project_path,
                save_intent,
                close_pinned,
                window,
                cx,
            );
        } else if close_pinned || !self.active_pane().read(cx).is_active_item_pinned() {
            let item_id = active_item.item_id();
            self.active_pane().update(cx, |pane, cx| {
                pane.close_item_by_id(item_id, save_intent, window, cx)
                    .detach_and_log_err(cx);
            });
        }
    }

    /// Closes all items with the given project path across all panes.
    pub fn close_items_with_project_path(
        &mut self,
        project_path: &ProjectPath,
        save_intent: SaveIntent,
        close_pinned: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panes = self.panes().to_vec();
        for pane in panes {
            pane.update(cx, |pane, cx| {
                pane.close_items_for_project_path(
                    project_path,
                    save_intent,
                    close_pinned,
                    window,
                    cx,
                )
                .detach_and_log_err(cx);
            });
        }
    }

    fn close_all_internal(
        &mut self,
        retain_active_pane: bool,
        save_intent: SaveIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let current_pane = self.active_pane();

        let mut tasks = Vec::new();

        if retain_active_pane {
            let current_pane_close = current_pane.update(cx, |pane, cx| {
                pane.close_other_items(
                    &CloseOtherItems {
                        save_intent: None,
                        close_pinned: false,
                    },
                    None,
                    window,
                    cx,
                )
            });

            tasks.push(current_pane_close);
        }

        for pane in self.panes() {
            if retain_active_pane && pane.entity_id() == current_pane.entity_id() {
                continue;
            }

            let close_pane_items = pane.update(cx, |pane: &mut Pane, cx| {
                pane.close_all_items(
                    &CloseAllItems {
                        save_intent: Some(save_intent),
                        close_pinned: false,
                    },
                    window,
                    cx,
                )
            });

            tasks.push(close_pane_items)
        }

        if tasks.is_empty() {
            None
        } else {
            Some(cx.spawn_in(window, async move |_, _| {
                for task in tasks {
                    task.await?
                }
                Ok(())
            }))
        }
    }

    pub fn is_dock_at_position_open(&self, position: DockPosition, cx: &mut Context<Self>) -> bool {
        self.dock_at_position(position).read(cx).is_open()
    }

    pub fn toggle_dock(
        &mut self,
        dock_side: DockPosition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // In unified mode the dock is not the presentation surface: toggling has to hide
        // and show the slot the content was routed to, in place.
        if self.in_scene() {
            let kinds = self
                .dock_at_position(dock_side)
                .read(cx)
                .panel_entries_kinds(cx);
            for kind in kinds {
                if self.toggle_kind_slot(&kind, window, cx) {
                    return;
                }
            }
        }

        let mut focus_center = false;
        let mut reveal_dock = false;

        let other_is_zoomed = self.zoomed.is_some() && self.zoomed_position != Some(dock_side);
        let was_visible = self.is_dock_at_position_open(dock_side, cx) && !other_is_zoomed;

        if let Some(panel) = self.dock_at_position(dock_side).read(cx).active_panel() {
            telemetry::event!(
                "Panel Button Clicked",
                name = panel.persistent_name(),
                toggle_state = !was_visible
            );
        }
        if was_visible {
            self.save_open_dock_positions(cx);
        }

        let dock = self.dock_at_position(dock_side);
        dock.update(cx, |dock, cx| {
            dock.set_open(!was_visible, window, cx);

            if dock.active_panel().is_none() {
                let Some(panel_ix) = dock
                    .first_enabled_panel_idx(cx)
                    .log_with_level(log::Level::Info)
                else {
                    return;
                };
                dock.activate_panel(panel_ix, window, cx);
            }

            if let Some(active_panel) = dock.active_panel() {
                if was_visible {
                    if active_panel
                        .panel_focus_handle(cx)
                        .contains_focused(window, cx)
                    {
                        focus_center = true;
                    }
                } else {
                    let focus_handle = active_panel.activation_focus_handle(cx);
                    window.focus(&focus_handle, cx);
                    reveal_dock = true;
                }
            }
        });

        if reveal_dock {
            self.dismiss_zoomed_items_to_reveal(Some(dock_side), window, cx);
        }

        if focus_center {
            self.active_pane
                .update(cx, |pane, cx| window.focus(&pane.focus_handle(cx), cx))
        }

        cx.notify();
        self.serialize_workspace(window, cx);
    }

    fn active_dock(&self, window: &Window, cx: &Context<Self>) -> Option<&Entity<Dock>> {
        self.all_docks().into_iter().find(|&dock| {
            dock.read(cx).is_open() && dock.focus_handle(cx).contains_focused(window, cx)
        })
    }

    fn close_active_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(dock) = self.active_dock(window, cx).cloned() {
            self.save_open_dock_positions(cx);
            dock.update(cx, |dock, cx| {
                dock.set_open(false, window, cx);
            });
            return true;
        }
        false
    }

    pub fn close_all_docks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_open_dock_positions(cx);
        for dock in self.all_docks() {
            dock.update(cx, |dock, cx| {
                dock.set_open(false, window, cx);
            });
        }

        cx.focus_self(window);
        cx.notify();
        self.serialize_workspace(window, cx);
    }

    fn get_open_dock_positions(&self, cx: &Context<Self>) -> Vec<DockPosition> {
        self.all_docks()
            .into_iter()
            .filter_map(|dock| {
                let dock_ref = dock.read(cx);
                if dock_ref.is_open() {
                    Some(dock_ref.position())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Saves the positions of currently open docks.
    ///
    /// Updates `last_open_dock_positions` with positions of all currently open
    /// docks, to later be restored by the 'Toggle All Docks' action.
    fn save_open_dock_positions(&mut self, cx: &mut Context<Self>) {
        let open_dock_positions = self.get_open_dock_positions(cx);
        if !open_dock_positions.is_empty() {
            self.last_open_dock_positions = open_dock_positions;
        }
    }

    /// Toggles all docks between open and closed states.
    ///
    /// If any docks are open, closes all and remembers their positions. If all
    /// docks are closed, restores the last remembered dock configuration.
    fn toggle_all_docks(
        &mut self,
        _: &ToggleAllDocks,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let open_dock_positions = self.get_open_dock_positions(cx);

        if !open_dock_positions.is_empty() {
            self.close_all_docks(window, cx);
        } else if !self.last_open_dock_positions.is_empty() {
            self.restore_last_open_docks(window, cx);
        }
    }

    /// Reopens docks from the most recently remembered configuration.
    ///
    /// Opens all docks whose positions are stored in `last_open_dock_positions`
    /// and clears the stored positions.
    fn restore_last_open_docks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let positions_to_open = std::mem::take(&mut self.last_open_dock_positions);

        for position in positions_to_open {
            let dock = self.dock_at_position(position);
            dock.update(cx, |dock, cx| dock.set_open(true, window, cx));
        }

        cx.focus_self(window);
        cx.notify();
        self.serialize_workspace(window, cx);
    }

    /// Transfer focus to the panel of the given type.
    pub fn focus_panel<T: Panel>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<T>> {
        let panel = self.focus_or_unfocus_panel::<T>(window, cx, &mut |_, _, _| true)?;
        panel.to_any().downcast().ok()
    }

    /// Focus the panel of the given type if it isn't already focused. If it is
    /// already focused, then transfer focus back to the workspace center.
    /// When the `close_panel_on_toggle` setting is enabled, also closes the
    /// panel when transferring focus back to the center.
    pub fn toggle_panel_focus<T: Panel>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut did_focus_panel = false;
        self.focus_or_unfocus_panel::<T>(window, cx, &mut |panel, window, cx| {
            did_focus_panel = !panel.panel_focus_handle(cx).contains_focused(window, cx);
            did_focus_panel
        });

        if !did_focus_panel && WorkspaceSettings::get_global(cx).close_panel_on_toggle {
            self.close_panel::<T>(window, cx);
        }

        telemetry::event!(
            "Panel Button Clicked",
            name = T::persistent_name(),
            toggle_state = did_focus_panel
        );

        did_focus_panel
    }

    pub fn focus_center_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // In a scene the active pane may be a panel's slot (the panel being toggled away
        // from) or a slot that was just hidden; focusing its item would leave focus where
        // the user asked it to leave, or inside something invisible.
        if self.in_scene() {
            if let Some(pane) = self.scene_content_pane(cx) {
                self.set_active_pane(&pane, window, cx);
                match pane.read(cx).active_item() {
                    Some(item) => item.item_focus_handle(cx).focus(window, cx),
                    None => window.focus(&pane.focus_handle(cx), cx),
                }
            }
            return;
        }
        if let Some(item) = self.active_item(cx) {
            item.item_focus_handle(cx).focus(window, cx);
        } else {
            log::error!("Could not find a focus target when switching focus to the center panes",);
        }
    }

    pub fn activate_panel_for_proto_id(
        &mut self,
        panel_id: PanelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Arc<dyn PanelHandle>> {
        let mut panel = None;
        for dock in self.all_docks() {
            if let Some(panel_index) = dock.read(cx).panel_index_for_proto_id(panel_id) {
                panel = dock.update(cx, |dock, cx| {
                    dock.activate_panel(panel_index, window, cx);
                    dock.set_open(true, window, cx);
                    dock.active_panel().cloned()
                });
                break;
            }
        }

        if panel.is_some() {
            cx.notify();
            self.serialize_workspace(window, cx);
        }

        panel
    }

    /// Focus or unfocus the given panel type, depending on the given callback.
    fn focus_or_unfocus_panel<T: Panel>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        should_focus: &mut dyn FnMut(&dyn PanelHandle, &mut Window, &mut App) -> bool,
    ) -> Option<Arc<dyn PanelHandle>> {
        if self.in_scene() {
            let panel = self.panel_of_type::<T>()?;

            // A container panel has no tab of its own; its slot stands in for it. Focusing
            // must only ever show the slot: `focus_panel` runs when a task starts, and
            // hiding a visible terminal slot then would bury the task's output.
            if let Some(kind) = panel.hosted_content_kind(cx) {
                if let Some(slot) = self.pane_for_kind(&kind, cx) {
                    if should_focus(panel.as_ref(), window, cx) {
                        if slot.read(cx).is_collapsed() {
                            self.set_slot_collapsed(&slot, false, window, cx);
                        }
                        window.focus(&slot.focus_handle(cx), cx);
                    } else {
                        self.focus_center_pane(window, cx);
                    }
                    self.serialize_workspace(window, cx);
                    cx.notify();
                }
                return Some(panel);
            }

            // A hidden slot must be shown before its tab can be focused, otherwise the
            // panel would be "focused" inside something that is collapsed.
            if let Some((pane, _)) = self.existing_panel_item(panel.panel_id(), cx)
                && pane.read(cx).is_collapsed()
            {
                self.set_slot_collapsed(&pane, false, window, cx);
            }

            let intent = if should_focus(panel.as_ref(), window, cx) {
                RevealPanel::Focus
            } else {
                RevealPanel::RestoreCenterFocus
            };
            return self.reveal_panel_tab(&panel, intent, window, cx);
        }

        let mut result_panel = None;
        let mut serialize = false;
        for dock in self.all_docks() {
            if let Some(panel_index) = dock.read(cx).panel_index_for_type::<T>() {
                let mut focus_center = false;
                let panel = dock.update(cx, |dock, cx| {
                    dock.activate_panel(panel_index, window, cx);

                    let panel = dock.active_panel().cloned();
                    if let Some(panel) = panel.as_ref() {
                        if should_focus(&**panel, window, cx) {
                            dock.set_open(true, window, cx);
                            panel.activation_focus_handle(cx).focus(window, cx);
                        } else {
                            focus_center = true;
                        }
                    }
                    panel
                });

                if focus_center {
                    self.active_pane
                        .update(cx, |pane, cx| window.focus(&pane.focus_handle(cx), cx))
                }

                result_panel = panel;
                serialize = true;
                break;
            }
        }

        if serialize {
            self.serialize_workspace(window, cx);
        }

        cx.notify();
        result_panel
    }

    fn panel_of_type<T: Panel>(&self) -> Option<Arc<dyn PanelHandle>> {
        self.panels_by_type.get(&TypeId::of::<T>()).cloned()
    }

    /// What a panel asking to be shown (`PanelEvent::Activate`) gets in a scene.
    pub(crate) fn reveal_panel_by_id(
        &mut self,
        panel_id: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.in_scene() {
            return;
        }
        let Some(panel) = self
            .panels
            .iter()
            .find(|panel| panel.panel_id() == panel_id)
            .cloned()
        else {
            return;
        };
        self.reveal_panel_tab(&panel, RevealPanel::Focus, window, cx);
    }

    /// Brings a panel's tab to the front of whichever pane holds it, opening it in a new
    /// panel pane on the right when it is not on screen anywhere.
    fn reveal_panel_tab(
        &mut self,
        panel: &Arc<dyn PanelHandle>,
        intent: RevealPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Arc<dyn PanelHandle>> {
        let focus = intent == RevealPanel::Focus;
        // A container panel (the terminal) has no tab; its slot is what gets shown.
        if let Some(kind) = panel.hosted_content_kind(cx) {
            let slot = self.pane_for_kind(&kind, cx)?;
            if slot.read(cx).is_collapsed() {
                self.set_slot_collapsed(&slot, false, window, cx);
            }
            if focus {
                window.focus(&slot.focus_handle(cx), cx);
            }
            cx.notify();
            return Some(panel.clone());
        }
        let pane = match self.existing_panel_item(panel.panel_id(), cx) {
            Some((pane, item)) => {
                if pane.read(cx).is_collapsed() {
                    self.set_slot_collapsed(&pane, false, window, cx);
                }
                pane.update(cx, |pane, cx| {
                    if let Some(index) = pane.index_for_item_id(item.item_id()) {
                        pane.activate_item(index, true, focus, window, cx);
                    }
                });
                pane
            }
            // The layout may declare a slot for a panel that had not finished loading
            // when it was applied. Honour that declaration instead of inventing a new
            // pane, otherwise the declared slot stays empty forever.
            None => {
                let kind = ContentKind::panel(panel.persistent_name());
                let pane = match self.pane_for_kind(&kind, cx) {
                    Some(pane) => {
                        if pane.read(cx).is_collapsed() {
                            self.set_slot_collapsed(&pane, false, window, cx);
                        }
                        pane
                    }
                    None => {
                        // Only grow the tree once the tab exists: a panel that cannot be
                        // presented as a tab would otherwise leave an empty column behind.
                        let pane = self.add_panel_pane(window, cx);
                        if self
                            .open_panel_in_pane(panel, &pane, true, window, cx)
                            .is_none()
                        {
                            self.force_remove_pane(&pane, &None, window, cx);
                            return None;
                        }
                        self.set_pane_kinds(&pane, vec![kind], cx);
                        pane.update(cx, |pane, cx| pane.set_close_pane_if_empty(false, cx));
                        // The panel opens on the side its dock is on, where the user
                        // expects it: the files on the left, not after the agent.
                        let side = match panel.position(window, cx) {
                            DockPosition::Left => SplitDirection::Left,
                            DockPosition::Right | DockPosition::Devices => SplitDirection::Right,
                            DockPosition::Bottom => SplitDirection::Down,
                        };
                        self.center.insert_pane_at_border(&pane, side, cx);
                        self.serialize_workspace(window, cx);
                        cx.notify();
                        return Some(panel.clone());
                    }
                };
                self.open_panel_in_pane(panel, &pane, true, window, cx)?;
                pane
            }
        };

        match intent {
            RevealPanel::Focus => window.focus(&pane.focus_handle(cx), cx),
            RevealPanel::RestoreCenterFocus => self.focus_center_pane(window, cx),
            RevealPanel::LeaveFocus => {}
        }

        self.serialize_workspace(window, cx);
        cx.notify();
        Some(panel.clone())
    }

    /// Open the panel of the given type
    pub fn open_panel<T: Panel>(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.in_scene() {
            if let Some(panel) = self.panel_of_type::<T>() {
                self.reveal_panel_tab(&panel, RevealPanel::LeaveFocus, window, cx);
            }
            return;
        }

        for dock in self.all_docks() {
            if let Some(panel_index) = dock.read(cx).panel_index_for_type::<T>() {
                dock.update(cx, |dock, cx| {
                    dock.activate_panel(panel_index, window, cx);
                    dock.set_open(true, window, cx);
                });
            }
        }
    }

    /// Open the panel of the given type, dismissing any zoomed items that
    /// would obscure it (e.g. a zoomed terminal).
    pub fn reveal_panel<T: Panel>(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dock_position = self.all_docks().iter().find_map(|dock| {
            let dock = dock.read(cx);
            dock.panel_index_for_type::<T>().map(|_| dock.position())
        });
        self.dismiss_zoomed_items_to_reveal(dock_position, window, cx);
        self.open_panel::<T>(window, cx);
    }

    pub fn close_panel<T: Panel>(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.in_scene() {
            let Some(panel) = self.panel_of_type::<T>() else {
                return;
            };
            if let Some((pane, item)) = self.existing_panel_item(panel.panel_id(), cx) {
                pane.update(cx, |pane, cx| {
                    pane.remove_item(item.item_id(), false, true, window, cx);
                });
            }
            return;
        }

        for dock in self.all_docks().iter() {
            dock.update(cx, |dock, cx| {
                if dock.panel::<T>().is_some() {
                    dock.set_open(false, window, cx)
                }
            })
        }
    }

    /// Resolved from the workspace's own registry rather than from the docks, so it
    /// still finds panels that are currently hosted in a pane instead of a dock.
    pub fn panel<T: Panel>(&self, cx: &App) -> Option<Entity<T>> {
        if let Some(panel) = self.panels_by_type.get(&TypeId::of::<T>()) {
            return panel.to_any().downcast().ok();
        }
        self.all_docks()
            .iter()
            .find_map(|dock| dock.read(cx).panel::<T>())
    }

    pub fn panels(&self) -> &[Arc<dyn PanelHandle>] {
        &self.panels
    }

    pub(crate) fn register_panel_item_instance(&mut self, panel_id: EntityId, item_id: EntityId) {
        self.panel_items_by_panel.insert(panel_id, item_id);
    }

    pub(crate) fn record_pending_panel_tab(&mut self, kind: Arc<str>, pane: WeakEntity<Pane>) {
        // Outside a scene the docks present panels; a restored tab would render the same
        // panel a second time.
        if !self.in_scene() {
            return;
        }
        self.pending_panel_tabs.push((kind, pane));
    }

    /// Places any restored-but-unresolved tabs for a panel that has just registered.
    fn place_pending_panel_tabs(
        &mut self,
        panel: &Arc<dyn PanelHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.in_scene() {
            self.pending_panel_tabs.clear();
            return;
        }
        let name = panel.persistent_name();
        let mut pending = Vec::new();
        self.pending_panel_tabs.retain(|(kind, pane)| {
            if kind.as_ref() == name {
                pending.push(pane.clone());
                false
            } else {
                true
            }
        });

        for pane in pending {
            let Some(pane) = pane.upgrade() else {
                continue;
            };
            self.open_panel_in_pane(panel, &pane, false, window, cx);
            let hosts_content = self.principal_slot(cx).as_ref() == Some(&pane)
                || pane.read(cx).accepts_kind(&ContentKind::editor());
            if !hosts_content {
                pane.update(cx, |pane, _| pane.hosts_panels = true);
            }
        }
    }

    /// Resolves the tab presenting a panel kind, whichever entity backs it.
    fn existing_item_for_kind(
        &self,
        kind: &ContentKind,
        cx: &App,
    ) -> Option<(Entity<Pane>, Box<dyn ItemHandle>)> {
        self.panes.iter().find_map(|pane| {
            let item = pane
                .read(cx)
                .items()
                .find(|item| item.content_kind(cx).as_ref() == Some(kind))?
                .boxed_clone();
            Some((pane.clone(), item))
        })
    }

    /// Resolves the tab currently presenting `panel_id`, if any.
    ///
    /// Stale map entries are harmless: an item that is no longer in its pane resolves
    /// to `None`, and the caller builds a fresh one.
    fn existing_panel_item(
        &self,
        panel_id: EntityId,
        cx: &App,
    ) -> Option<(Entity<Pane>, Box<dyn ItemHandle>)> {
        let item_id = *self.panel_items_by_panel.get(&panel_id)?;
        // Scans the panes rather than consulting `panes_by_item`, which is filled from a
        // deferred pane event: during a single synchronous pass — applying a layout — the
        // index is still empty and a panel would be handed a second tab.
        self.panes.iter().find_map(|pane| {
            let item = pane
                .read(cx)
                .items()
                .find(|item| item.item_id() == item_id)?
                .boxed_clone();
            Some((pane.clone(), item))
        })
    }

    /// Presents a panel as a tab of `pane`.
    ///
    /// Panels are workspace singletons and [`Pane::add_item`] only dedupes within a
    /// single pane, so an existing tab elsewhere in the tree is moved here rather than
    /// duplicated.
    pub fn open_panel_in_pane(
        &mut self,
        panel: &Arc<dyn PanelHandle>,
        pane: &Entity<Pane>,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Box<dyn ItemHandle>> {
        let panel_id = panel.panel_id();
        let kind = ContentKind::panel(panel.persistent_name());

        // Also matched on the content kind: a kind maps to one slot and one tab, so a
        // second entity of the same panel type reuses the existing tab instead of
        // rendering the panel twice. `remove_panel` closes a removed panel's tab, so this
        // never resurrects a stale one.
        if let Some((existing_pane, existing_item)) = self
            .existing_panel_item(panel_id, cx)
            .or_else(|| self.existing_item_for_kind(&kind, cx))
        {
            if &existing_pane == pane {
                if activate {
                    pane.update(cx, |pane, cx| {
                        if let Some(index) = pane.index_for_item_id(existing_item.item_id()) {
                            pane.activate_item(index, true, true, window, cx);
                        }
                    });
                }
                return Some(existing_item);
            }

            existing_pane.update(cx, |existing_pane, cx| {
                existing_pane.remove_item(existing_item.item_id(), false, false, window, cx);
            });
            pane.update(cx, |pane, cx| {
                pane.add_item(
                    existing_item.boxed_clone(),
                    activate,
                    activate,
                    None,
                    window,
                    cx,
                );
            });
            return Some(existing_item);
        }

        let item = panel_item::PanelItemRegistry::build(panel, window, cx)?;
        // Registered here rather than relying on `Item::added_to_workspace`, which runs
        // from a deferred pane event: applying a layout creates every slot in one
        // synchronous pass, and a dedup map that is still empty during that pass hands
        // out a second tab for a panel that already has one.
        self.register_panel_item_instance(panel_id, item.item_id());
        pane.update(cx, |pane, cx| {
            pane.add_item(item.boxed_clone(), activate, activate, None, window, cx);
        });
        Some(item)
    }

    pub fn panel_for_persistent_name(&self, name: &str) -> Option<&Arc<dyn PanelHandle>> {
        self.panels
            .iter()
            .find(|panel| panel.persistent_name() == name)
    }

    // If a dock panel is zoomed, focus it instead of the center pane.
    // Otherwise, focusing the center pane triggers dismiss_zoomed_items_to_reveal
    // which closes the zoomed dock.
    pub fn fallback_focus_handle(&self, window: &Window, cx: &App) -> FocusHandle {
        self.all_docks()
            .into_iter()
            .find_map(|dock| {
                let dock = dock.read(cx);
                if !dock.is_open() {
                    return None;
                }
                let panel = dock.active_panel()?;
                if panel.is_zoomed(window, cx) {
                    Some(panel.activation_focus_handle(cx))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| self.active_pane.read(cx).focus_handle(cx))
    }

    fn dismiss_zoomed_items_to_reveal(
        &mut self,
        dock_to_reveal: Option<DockPosition>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // If a center pane is zoomed, unzoom it.
        for pane in &self.panes {
            if pane != &self.active_pane || dock_to_reveal.is_some() {
                pane.update(cx, |pane, cx| pane.set_zoomed(false, cx));
            }
        }

        // A bottom dock zoomed in place leaves the side docks visible, so revealing one of
        // them doesn't have to hide it.
        let keep_bottom_zoom = self.bottom_dock_zoomed_inline(cx)
            && dock_to_reveal.is_some_and(|position| position != DockPosition::Bottom);

        // If another dock is zoomed, hide it.
        let mut focus_center = false;
        for dock in self.all_docks() {
            dock.update(cx, |dock, cx| {
                if Some(dock.position()) != dock_to_reveal
                    && !(keep_bottom_zoom && dock.position() == DockPosition::Bottom)
                    && let Some(panel) = dock.active_panel()
                    && panel.is_zoomed(window, cx)
                {
                    focus_center |= panel.panel_focus_handle(cx).contains_focused(window, cx);
                    dock.set_open(false, window, cx);
                }
            });
        }

        if focus_center {
            self.active_pane
                .update(cx, |pane, cx| window.focus(&pane.focus_handle(cx), cx))
        }

        if self.zoomed_position != dock_to_reveal && !keep_bottom_zoom {
            self.zoomed = None;
            self.zoomed_position = None;
            cx.emit(Event::ZoomChanged);
        }

        cx.notify();
    }

    fn add_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<Pane> {
        let pane = cx.new(|cx| {
            let mut pane = Pane::new(
                self.weak_handle(),
                self.project.clone(),
                self.pane_history_timestamp.clone(),
                None,
                NewFile.boxed_clone(),
                true,
                window,
                cx,
            );
            pane.set_can_split(Some(Arc::new(|_, _, _, _| true)));
            pane
        });
        cx.subscribe_in(&pane, window, Self::handle_pane_event)
            .detach();
        self.panes.push(pane.clone());

        window.focus(&pane.focus_handle(cx), cx);

        cx.emit(Event::PaneAdded(pane.clone()));
        pane
    }

    /// The visible pane that focus returns to in a scene: the last content pane the user
    /// worked in, else the editor slot, else the principal slot.
    fn scene_content_pane(&self, cx: &App) -> Option<Entity<Pane>> {
        let visible = |pane: &Entity<Pane>| !pane.read(cx).is_collapsed();
        let content = |pane: &Entity<Pane>| visible(pane) && !pane.read(cx).hosts_panels;
        self.last_active_center_pane
            .as_ref()
            .and_then(|pane| pane.upgrade())
            .filter(|pane| content(pane) && self.center.panes().contains(&pane))
            .or_else(|| {
                self.pane_for_kind(&ContentKind::editor(), cx)
                    .filter(|pane| visible(pane))
            })
            .or_else(|| self.principal_slot(cx).filter(|pane| visible(pane)))
            .or_else(|| {
                self.center
                    .panes()
                    .into_iter()
                    .find(|pane| content(pane))
                    .cloned()
            })
            .or_else(|| {
                self.center
                    .panes()
                    .into_iter()
                    .find(|pane| visible(pane))
                    .cloned()
            })
    }

    /// Where an item opened "in the active pane" goes in a scene.
    ///
    /// The active pane is often a terminal or panel slot, or a slot the user hid; a
    /// settings page or a diff dropped there lands among the terminals or out of sight.
    /// Such an item goes to its own kind's slot, or to the editor slot.
    fn scene_target_for_item(&self, item: &dyn ItemHandle, cx: &App) -> Entity<Pane> {
        let active = self.active_pane.clone();
        let kind = item.content_kind(cx).unwrap_or_else(ContentKind::editor);
        let active_fits = {
            let pane = active.read(cx);
            !pane.is_collapsed()
                && (pane.accepts_kind(&kind)
                    || (pane.accepts_kinds().is_empty() && !pane.hosts_panels))
        };
        if active_fits {
            return active;
        }
        self.pane_for_kind(&kind, cx)
            .or_else(|| self.pane_for_kind(&ContentKind::editor(), cx))
            .or_else(|| self.principal_slot(cx))
            .unwrap_or(active)
    }

    /// The pane the layout designates for `kind`.
    ///
    /// Returns `None` when no slot declares the kind, which is always the case in dock
    /// mode: callers then keep their previous behaviour instead of changing where things
    /// open.
    pub fn pane_for_kind(&self, kind: &ContentKind, cx: &App) -> Option<Entity<Pane>> {
        // Declarations left over from a scene must not steer content once the window is
        // back on the docks.
        if !self.in_scene() {
            return None;
        }
        self.panes
            .iter()
            .find(|pane| pane.read(cx).accepts_kind(kind))
            .cloned()
    }

    /// Where a newly opened file should go.
    ///
    /// The last focused pane wins while it is still an editor pane, so splitting the
    /// editor keeps working. Once focus has moved to a panel slot, opening a file falls
    /// back to the declared `Editor` slot instead of dropping the file into the panel.
    fn editor_target_pane(&self, cx: &App) -> Option<WeakEntity<Pane>> {
        let editor_kind = ContentKind::editor();

        if let Some(last_active) = self
            .last_active_center_pane
            .clone()
            .and_then(|pane| pane.upgrade())
            && last_active.read(cx).accepts_kind(&editor_kind)
        {
            return Some(last_active.downgrade());
        }

        self.pane_for_kind(&editor_kind, cx)
            .or_else(|| self.principal_slot(cx))
            .map(|pane| pane.downgrade())
            .or_else(|| self.last_active_center_pane.clone())
    }

    /// Hides or shows the slot declared for `kind`, in place.
    ///
    /// Returns `false` when no slot declares the kind, so dock-mode callers fall through
    /// to their existing toggle.
    pub fn toggle_kind_slot(
        &mut self,
        kind: &ContentKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(pane) = self.pane_for_kind(kind, cx) else {
            return false;
        };

        let collapsing = !pane.read(cx).is_collapsed();
        if !self.set_slot_collapsed(&pane, collapsing, window, cx) {
            return false;
        }

        if collapsing {
            // Focus cannot stay in something that is no longer visible.
            if pane.read(cx).has_focus(window, cx) {
                self.focus_center_pane(window, cx);
            }
        } else {
            window.focus(&pane.focus_handle(cx), cx);
        }

        self.serialize_workspace(window, cx);
        cx.notify();
        true
    }

    /// Adds `item` to the slot declared for `kind`.
    ///
    /// Returns `false` when the layout declares no such slot, so callers keep their own
    /// placement and behaviour in dock mode is unchanged.
    pub fn add_item_to_kind_slot(
        &mut self,
        kind: &ContentKind,
        item: Box<dyn ItemHandle>,
        focus_item: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        // In a scene, content without a slot of its own goes to the principal slot rather
        // than to whatever pane was focused last, which may be a panel's slot.
        let Some(pane) = self
            .pane_for_kind(kind, cx)
            .or_else(|| self.pane_for_kind(&ContentKind::editor(), cx))
            .or_else(|| self.principal_slot(cx))
        else {
            return false;
        };
        // An empty slot is hidden; routing content to it is what brings it back.
        if pane.read(cx).is_collapsed() {
            self.set_slot_collapsed(&pane, false, window, cx);
        }
        pane.update(cx, |pane, cx| {
            pane.add_item(item, true, focus_item, None, window, cx);
        });
        true
    }

    /// Shows a hidden slot that content is being opened in, so what was just opened is
    /// not out of sight. Panes outside a scene are never hidden.
    fn reveal_scene_slot(&mut self, pane: &Entity<Pane>, window: &mut Window, cx: &mut App) {
        if self.in_scene() && pane.read(cx).is_collapsed() {
            self.set_slot_collapsed(pane, false, window, cx);
        }
    }

    /// Collapses or expands a slot, telling its active item whether it is on screen.
    ///
    /// Views that own native subviews hide them from `Panel::set_active`, which
    /// `Item::deactivated` drives — the iOS simulator's child window is the case that
    /// matters, since a native window is not clipped by its host and would otherwise stay
    /// visible over the collapsed slot.
    fn set_slot_collapsed(
        &mut self,
        pane: &Entity<Pane>,
        collapsed: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        // Hidden first, then collapsed, so the active item is told before it stops being
        // laid out; shown after expanding, once it has a place on screen again.
        if collapsed {
            pane.update(cx, |pane, cx| {
                pane.set_active_item_visible(false, window, cx)
            });
        }
        if !self.center.set_pane_collapsed(pane, collapsed, cx) {
            if collapsed {
                pane.update(cx, |pane, cx| {
                    pane.set_active_item_visible(true, window, cx)
                });
            }
            return false;
        }
        if !collapsed {
            pane.update(cx, |pane, cx| {
                pane.set_active_item_visible(true, window, cx)
            });
        }
        true
    }

    /// Declares which content kinds route to `pane`, making it that content's slot.
    pub fn set_pane_kinds(
        &mut self,
        pane: &Entity<Pane>,
        kinds: Vec<ContentKind>,
        cx: &mut Context<Self>,
    ) {
        // A kind has exactly one destination, so claiming it takes it from whoever held it.
        for other in self.panes.clone() {
            if &other == pane {
                continue;
            }
            let retained = other
                .read(cx)
                .accepts_kinds()
                .iter()
                .filter(|existing| !kinds.contains(existing))
                .cloned()
                .collect::<Vec<_>>();
            if retained.len() != other.read(cx).accepts_kinds().len() {
                other.update(cx, |other, cx| other.set_accepts_kinds(retained, cx));
            }
        }
        pane.update(cx, |pane, cx| pane.set_accepts_kinds(kinds, cx));
    }

    /// Recovers the `hosts_panels` flag after a restore.
    ///
    /// The flag is derived from the pane's contents rather than persisted, which keeps
    /// the serialized pane schema unchanged: a pane holding nothing but panels is a
    /// panel pane by definition.
    fn mark_panel_panes(&mut self, cx: &mut Context<Self>) {
        let panes = self.panes.clone();
        for pane in panes {
            let views = pane
                .read(cx)
                .items()
                .map(|item| item.to_any_view())
                .collect::<Vec<_>>();
            let hosts_panels = !views.is_empty()
                && views
                    .iter()
                    .all(|view| panel_item::PanelItemRegistry::is_panel_item(view, cx));
            pane.update(cx, |pane, _| pane.hosts_panels = hosts_panels);
        }
    }

    /// Creates a pane dedicated to hosting panels, so it is excluded from the panes
    /// that files can be opened into.
    pub fn add_panel_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<Pane> {
        let pane = self.add_pane(window, cx);
        pane.update(cx, |pane, cx| {
            pane.hosts_panels = true;
            // Splitting stays enabled: dropping a tab on this pane's edge is how a column
            // or row gets inserted, which is the only way to compose the layout.
            pane.set_can_navigate(false, cx);
        });
        pane
    }

    /// Replaces the whole pane tree with `root`.
    ///
    /// Panes that `root` does not contain are torn down. Panes that it does contain are
    /// reused as-is, so open editors and panel state survive a layout change.
    pub fn apply_pane_layout(&mut self, root: Member, window: &mut Window, cx: &mut Context<Self>) {
        let mut kept = Vec::new();
        root.collect_panes(&mut kept);
        let kept = kept.into_iter().cloned().collect::<Vec<_>>();

        for pane in self.panes.clone() {
            if kept.contains(&pane) {
                continue;
            }
            self.force_remove_pane(&pane, &None, window, cx);
            self.unfollow_in_pane(&pane, window, cx);
            self.last_leaders_by_pane.remove(&pane.downgrade());
            for removed_item in pane.read(cx).items() {
                self.panes_by_item.remove(&removed_item.item_id());
            }
        }

        self.maximized_pane = None;
        self.center = PaneGroup::with_root(root);
        self.center.set_is_center(true);
        self.center.mark_positions(cx);

        let editor_pane = kept
            .iter()
            .find(|pane| !pane.read(cx).hosts_panels)
            .or_else(|| kept.first())
            .cloned();
        if let Some(editor_pane) = editor_pane {
            self.last_active_center_pane = Some(editor_pane.downgrade());
            self.set_active_pane(&editor_pane, window, cx);
            window.focus(&editor_pane.focus_handle(cx), cx);
        }

        self.serialize_workspace(window, cx);
        cx.notify();
    }

    pub fn add_item_to_center(
        &mut self,
        item: Box<dyn ItemHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(center_pane) = self.editor_target_pane(cx) {
            if let Some(center_pane) = center_pane.upgrade() {
                self.reveal_scene_slot(&center_pane, window, cx);
                center_pane.update(cx, |pane, cx| {
                    pane.add_item(item, true, true, None, window, cx)
                });
                true
            } else {
                false
            }
        } else {
            false
        }
    }

    pub fn add_item_to_active_pane(
        &mut self,
        item: Box<dyn ItemHandle>,
        destination_index: Option<usize>,
        focus_item: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let pane = if self.in_scene() {
            let pane = self.scene_target_for_item(item.as_ref(), cx);
            self.reveal_scene_slot(&pane, window, cx);
            pane
        } else {
            self.active_pane.clone()
        };
        self.add_item(pane, item, destination_index, false, focus_item, window, cx)
    }

    pub fn add_item(
        &mut self,
        pane: Entity<Pane>,
        item: Box<dyn ItemHandle>,
        destination_index: Option<usize>,
        activate_pane: bool,
        focus_item: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        pane.update(cx, |pane, cx| {
            pane.add_item(
                item,
                activate_pane,
                focus_item,
                destination_index,
                window,
                cx,
            )
        });
    }

    pub fn split_item(
        &mut self,
        split_direction: SplitDirection,
        item: Box<dyn ItemHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_pane = self.split_pane(self.active_pane.clone(), split_direction, window, cx);
        self.add_item(new_pane, item, None, true, true, window, cx);
    }

    pub fn open_abs_path(
        &mut self,
        abs_path: PathBuf,
        options: OpenOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<Box<dyn ItemHandle>>> {
        cx.spawn_in(window, async move |workspace, cx| {
            let open_paths_task_result = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_paths(vec![abs_path.clone()], options, None, window, cx)
                })
                .with_context(|| format!("open abs path {abs_path:?} task spawn"))?
                .await;
            anyhow::ensure!(
                open_paths_task_result.len() == 1,
                "open abs path {abs_path:?} task returned incorrect number of results"
            );
            match open_paths_task_result
                .into_iter()
                .next()
                .expect("ensured single task result")
            {
                Some(open_result) => {
                    open_result.with_context(|| format!("open abs path {abs_path:?} task join"))
                }
                None => anyhow::bail!("open abs path {abs_path:?} task returned None"),
            }
        })
    }

    pub fn split_abs_path(
        &mut self,
        abs_path: PathBuf,
        visible: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<Box<dyn ItemHandle>>> {
        let project_path_task =
            Workspace::project_path_for_path(self.project.clone(), &abs_path, visible, cx);
        cx.spawn_in(window, async move |this, cx| {
            let (_, path) = project_path_task.await?;
            this.update_in(cx, |this, window, cx| this.split_path(path, window, cx))?
                .await
        })
    }

    /// Passing `None` for `pane` uses the default destination and honors
    /// `reveal_if_open`. Passing a pane explicitly limits reuse and opening to
    /// that pane.
    pub fn open_path(
        &mut self,
        path: impl Into<ProjectPath>,
        pane: Option<WeakEntity<Pane>>,
        focus_item: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Box<dyn ItemHandle>>> {
        self.open_path_preview(path, pane, focus_item, false, true, window, cx)
    }

    pub fn open_path_preview(
        &mut self,
        path: impl Into<ProjectPath>,
        pane: Option<WeakEntity<Pane>>,
        focus_item: bool,
        allow_preview: bool,
        activate: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Box<dyn ItemHandle>>> {
        let reveal_if_open = pane.is_none() && WorkspaceSettings::get_global(cx).reveal_if_open;
        let requested_pane = pane.unwrap_or_else(|| {
            self.editor_target_pane(cx).unwrap_or_else(|| {
                self.panes
                    .first()
                    .expect("There must be an active pane")
                    .downgrade()
            })
        });
        if let Some(pane) = requested_pane.upgrade() {
            self.reveal_scene_slot(&pane, window, cx);
        }

        let workspace = self.weak_self.clone();
        let project_path = path.into();
        let task = self.load_path(project_path.clone(), window, cx);
        window.spawn(cx, async move |cx| {
            let (project_entry_id, build_item) = task.await?;
            let pane = if reveal_if_open {
                workspace
                    .read_with(cx, |workspace, cx| {
                        workspace.pane_containing_project_item(
                            &requested_pane,
                            project_entry_id,
                            &project_path,
                            cx,
                        )
                    })
                    .ok()
                    .flatten()
                    .map(|pane| pane.downgrade())
                    .unwrap_or(requested_pane)
            } else {
                requested_pane
            };

            pane.update_in(cx, |pane, window, cx| {
                pane.open_item(
                    project_entry_id,
                    project_path,
                    focus_item,
                    allow_preview,
                    activate,
                    None,
                    window,
                    cx,
                    build_item,
                )
            })
        })
    }

    fn pane_containing_project_item(
        &self,
        requested_pane: &WeakEntity<Pane>,
        project_entry_id: Option<ProjectEntryId>,
        project_path: &ProjectPath,
        cx: &App,
    ) -> Option<Entity<Pane>> {
        let pane_contains_project_item = |pane: &Entity<Pane>| {
            pane.read(cx).items().any(|item| {
                if item.buffer_kind(cx) != ItemBufferKind::Singleton {
                    return false;
                }

                if let Some(project_entry_id) = project_entry_id {
                    item.project_entry_ids(cx).as_slice() == [project_entry_id]
                } else {
                    item.project_path(cx).as_ref() == Some(project_path)
                }
            })
        };

        let requested_pane = requested_pane.upgrade();
        if let Some(requested_pane) = requested_pane.as_ref()
            && pane_contains_project_item(requested_pane)
        {
            return Some(requested_pane.clone());
        }

        self.panes.iter().find_map(|pane| {
            if requested_pane.as_ref() == Some(pane) || !pane_contains_project_item(pane) {
                None
            } else {
                Some(pane.clone())
            }
        })
    }

    /// Opens a URL or file path, intelligently routing to the appropriate handler:
    ///
    /// - `http://` and `https://` URLs are opened in the system's default browser
    /// - `file://` URIs are opened as files in the editor
    /// - Paths without a URL scheme are treated as file paths:
    ///   - Absolute paths are opened directly
    ///   - Relative paths are first resolved against `base_path` (if provided),
    ///     then against visible project worktrees
    /// - Other URI schemes (e.g., `mailto:`, `vscode:`) are passed to the system handler
    ///
    /// # Arguments
    /// * `url_or_path` - The URL or file path to open
    /// * `base_path` - Optional base directory for resolving relative paths (e.g., the
    ///   directory containing a markdown file). If not provided, relative paths are
    ///   resolved against project worktrees.
    ///
    /// This method provides a unified way to handle links that may be either URLs
    /// or file paths, such as those found in markdown documents, terminal output,
    /// or LSP responses.
    pub fn open_url_or_file(
        &mut self,
        url_or_path: &str,
        base_path: Option<&Path>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut open_abs_path = |this: &mut Self, path, cx: &mut _| {
            let url_or_path = url_or_path.to_owned();
            let task = this.open_abs_path(
                path,
                OpenOptions {
                    visible: Some(OpenVisible::None),
                    ..Default::default()
                },
                window,
                cx,
            );
            (**cx)
                .spawn(async move |cx| {
                    if task.await.is_err() {
                        cx.update(|cx| cx.open_url(&url_or_path));
                    }
                })
                .detach();
        };

        if let Ok(url) = Url::parse(url_or_path) {
            match url.scheme() {
                "http" | "https" => cx.open_url(url_or_path),
                "file" => open_abs_path(self, PathBuf::from(url.path()), cx),
                _ => cx.open_url(url_or_path),
            }
            return;
        }

        // Not a valid URL - treat as a file path
        let project = self.project();
        let path_style = project.read(cx).path_style(cx);
        let project_is_local = project.read(cx).is_local();

        // If it's an absolute path, open it directly
        if path_style.has_root(Path::new(url_or_path)) {
            open_abs_path(self, PathBuf::from(url_or_path), cx);
            return;
        }

        let path = Path::new(url_or_path);
        // Try to resolve relative path against base_path first
        let path_from_base = if let Some(base) = base_path {
            let resolved_path = path_style.join(base, path);
            if project_is_local {
                if resolved_path.exists() {
                    open_abs_path(self, resolved_path, cx);
                    return;
                }
                None
            } else {
                Some(resolved_path)
            }
        } else {
            None
        };

        // Try to resolve against project worktrees
        let project_path = project.update(cx, |project, cx| {
            path_from_base
                .as_deref()
                .and_then(|base_path| project.find_project_path(base_path, cx))
                .or_else(|| project.find_project_path(path, cx))
        });
        if let Some(project_path) = project_path {
            let url_or_path = url_or_path.to_owned();
            let task = self.open_path(project_path, None, true, window, cx);
            (**cx)
                .spawn(async move |cx| {
                    if task.await.is_err() {
                        cx.update(|cx| cx.open_url(&url_or_path));
                    }
                })
                .detach();
            return;
        }

        // Couldn't resolve as a file path - try opening as URL anyway
        // (the OS might be able to handle it)
        cx.open_url(url_or_path);
    }

    pub fn split_path(
        &mut self,
        path: impl Into<ProjectPath>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<Box<dyn ItemHandle>>> {
        self.split_path_preview(path, false, None, window, cx)
    }

    pub fn split_path_preview(
        &mut self,
        path: impl Into<ProjectPath>,
        allow_preview: bool,
        split_direction: Option<SplitDirection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<Box<dyn ItemHandle>>> {
        let pane = self.editor_target_pane(cx).unwrap_or_else(|| {
            self.panes
                .first()
                .expect("There must be an active pane")
                .downgrade()
        });
        if let Some(pane) = pane.upgrade() {
            self.reveal_scene_slot(&pane, window, cx);
        }

        if let Member::Pane(center_pane) = &self.center.root
            && center_pane.read(cx).items_len() == 0
        {
            return self.open_path(path, Some(pane), true, window, cx);
        }

        let project_path = path.into();
        let task = self.load_path(project_path.clone(), window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let (project_entry_id, build_item) = task.await?;
            this.update_in(cx, move |this, window, cx| -> Option<_> {
                let pane = pane.upgrade()?;
                let new_pane = this.split_pane(
                    pane,
                    split_direction.unwrap_or(SplitDirection::Right),
                    window,
                    cx,
                );
                new_pane.update(cx, |new_pane, cx| {
                    Some(new_pane.open_item(
                        project_entry_id,
                        project_path,
                        true,
                        allow_preview,
                        true,
                        None,
                        window,
                        cx,
                        build_item,
                    ))
                })
            })
            .map(|option| option.context("pane was dropped"))?
        })
    }

    fn open_readme(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<()> {
        if WorkspaceSettings::get_global(cx).on_new_window != settings::OnNewWindow::Readme
            || self.items(cx).next().is_some()
        {
            return Task::ready(());
        }

        let project = self.project.clone();
        let mut candidates = Vec::new();
        for worktree in project.read(cx).visible_worktrees(cx) {
            let worktree = worktree.read(cx);
            for file_name in [
                "README.md",
                "readme.md",
                "Readme.md",
                "README",
                "readme",
                "Readme",
                "README.txt",
                "readme.txt",
                "Readme.txt",
            ] {
                let Some(path) = RelPath::from_unix_str(file_name).ok() else {
                    continue;
                };
                let metadata = project
                    .read(cx)
                    .resolve_abs_path(&worktree.absolutize(path).to_string_lossy(), cx);
                let path = ProjectPath {
                    worktree_id: worktree.id(),
                    path: Arc::from(path),
                };
                candidates.push((path, metadata));
            }
        }
        let pane = self.active_pane().downgrade();
        cx.spawn_in(window, async move |workspace, cx| {
            for (path, metadata) in candidates {
                if !metadata.await.is_some_and(|metadata| metadata.is_file()) {
                    continue;
                }
                let worktree_id = path.worktree_id;
                let Ok(Some(task)) = workspace.update_in(cx, |workspace, window, cx| {
                    if WorkspaceSettings::get_global(cx).on_new_window
                        != settings::OnNewWindow::Readme
                        || workspace.items(cx).next().is_some()
                        || project.read(cx).worktree_for_id(worktree_id, cx).is_none()
                        || pane.upgrade().is_none()
                    {
                        return None;
                    }
                    Some(workspace.load_path(path.clone(), window, cx))
                }) else {
                    return;
                };
                let (entry_id, build_item) = match task.await {
                    Ok(loaded) => loaded,
                    Err(error) => {
                        log::debug!("Skipping README candidate {path:?}: {error:#}");
                        continue;
                    }
                };
                workspace
                    .update_in(cx, |workspace, window, cx| {
                        if WorkspaceSettings::get_global(cx).on_new_window
                            != settings::OnNewWindow::Readme
                            || workspace.items(cx).next().is_some()
                            || project.read(cx).worktree_for_id(worktree_id, cx).is_none()
                        {
                            return;
                        }
                        let Some(pane) = pane.upgrade() else {
                            return;
                        };
                        let focus_item = workspace.owns_window_chrome();
                        pane.update(cx, |pane, cx| {
                            pane.open_item(
                                entry_id, path, focus_item, true, true, None, window, cx,
                                build_item,
                            );
                        });
                    })
                    .ok();
                return;
            }
        })
    }

    fn load_path(
        &mut self,
        path: ProjectPath,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<(Option<ProjectEntryId>, WorkspaceItemBuilder)>> {
        let registry = cx.default_global::<ProjectItemRegistry>().clone();
        registry.open_path(self.project(), &path, window, cx)
    }

    pub fn find_project_item<T>(
        &self,
        pane: &Entity<Pane>,
        project_item: &Entity<T::Item>,
        cx: &App,
    ) -> Option<Entity<T>>
    where
        T: ProjectItem,
    {
        use project::ProjectItem as _;
        let project_item = project_item.read(cx);
        let entry_id = project_item.entry_id(cx);
        let project_path = project_item.project_path(cx);

        let mut item = None;
        if let Some(entry_id) = entry_id {
            item = pane.read(cx).item_for_entry(entry_id, cx);
        }
        if item.is_none()
            && let Some(project_path) = project_path
        {
            item = pane.read(cx).item_for_path(project_path, cx);
        }

        item.and_then(|item| item.downcast::<T>())
    }

    /// Passing `None` for `pane` uses the active pane as the default destination
    /// and honors `reveal_if_open`. Passing a pane explicitly limits reuse and
    /// opening to that pane.
    pub fn open_project_item<T>(
        &mut self,
        pane: Option<Entity<Pane>>,
        project_item: Entity<T::Item>,
        activate_pane: bool,
        focus_item: bool,
        keep_old_preview: bool,
        allow_new_preview: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<T>
    where
        T: ProjectItem,
    {
        let reveal_if_open = pane.is_none() && WorkspaceSettings::get_global(cx).reveal_if_open;
        let requested_pane = pane.unwrap_or_else(|| self.active_pane.clone());
        let existing_item = self
            .find_project_item(&requested_pane, &project_item, cx)
            .map(|item| (requested_pane.clone(), item))
            .or_else(|| {
                if reveal_if_open {
                    self.panes.iter().find_map(|pane| {
                        if pane == &requested_pane {
                            None
                        } else {
                            self.find_project_item(pane, &project_item, cx)
                                .map(|item| (pane.clone(), item))
                        }
                    })
                } else {
                    None
                }
            });
        let pane = existing_item
            .as_ref()
            .map(|(pane, _)| pane.clone())
            .unwrap_or(requested_pane);
        let old_item_id = pane.read(cx).active_item().map(|item| item.item_id());

        if let Some((_, item)) = existing_item {
            if !keep_old_preview
                && let Some(old_id) = old_item_id
                && old_id != item.item_id()
            {
                // switching to a different item, so unpreview old active item
                pane.update(cx, |pane, _| {
                    pane.unpreview_item_if_preview(old_id);
                });
            }

            self.activate_item(&item, activate_pane, focus_item, window, cx);
            if !allow_new_preview {
                pane.update(cx, |pane, _| {
                    pane.unpreview_item_if_preview(item.item_id());
                });
            }
            return item;
        }

        let item = pane.update(cx, |pane, cx| {
            cx.new(|cx| {
                T::for_project_item(self.project().clone(), Some(pane), project_item, window, cx)
            })
        });
        let mut destination_index = None;
        pane.update(cx, |pane, cx| {
            if !keep_old_preview && let Some(old_id) = old_item_id {
                pane.unpreview_item_if_preview(old_id);
            }
            if allow_new_preview {
                destination_index = pane.replace_preview_item_id(item.item_id(), window, cx);
            }
        });

        self.add_item(
            pane,
            Box::new(item.clone()),
            destination_index,
            activate_pane,
            focus_item,
            window,
            cx,
        );
        item
    }

    pub fn open_shared_screen(
        &mut self,
        peer_id: PeerId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(shared_screen) =
            self.shared_screen_for_peer(peer_id, &self.active_pane, window, cx)
        {
            self.active_pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(shared_screen), false, true, None, window, cx)
            });
        }
    }

    pub fn auto_watch_state(&self) -> &AutoWatch {
        &self.auto_watch
    }

    fn next_watched_peer(&self, cx: &App) -> Option<PeerId> {
        self.active_call()
            .and_then(|call| call.peer_ids_with_video_tracks(cx).first().copied())
    }

    pub fn toggle_auto_watch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.auto_watch.enabled() {
            self.auto_watch = AutoWatch::Off;
            cx.notify();
            return;
        }

        let active_pane = self.active_pane.clone();
        self.unfollow_in_pane(&active_pane, window, cx);

        let local_is_sharing = self
            .active_call()
            .map_or(false, |call| call.is_sharing_screen(cx));

        if local_is_sharing {
            self.auto_watch = AutoWatch::Paused;
        } else {
            let watched_peer = self.next_watched_peer(cx);
            self.auto_watch = AutoWatch::Active { watched_peer };

            if let Some(peer_id) = watched_peer {
                self.open_shared_screen(peer_id, window, cx);
            }
        }

        cx.notify();
    }

    fn handle_auto_watch_video_tracks_changed(
        &mut self,
        peer_id: PeerId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let AutoWatch::Active { watched_peer } = self.auto_watch else {
            return;
        };

        let peer_is_sharing = self.active_call().map_or(false, |call| {
            call.peer_ids_with_video_tracks(cx).contains(&peer_id)
        });
        let should_watch_peer = peer_is_sharing && watched_peer.is_none();
        let watched_peer_stopped_sharing = watched_peer == Some(peer_id) && !peer_is_sharing;

        if should_watch_peer || watched_peer_stopped_sharing {
            let next_watched_peer = if should_watch_peer {
                Some(peer_id)
            } else {
                self.next_watched_peer(cx)
            };

            self.auto_watch = AutoWatch::Active {
                watched_peer: next_watched_peer,
            };

            if let Some(next_watched_peer) = next_watched_peer {
                self.open_shared_screen(next_watched_peer, window, cx);
            }
        }
    }

    fn handle_auto_watch_local_share_stopped(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let AutoWatch::Paused = self.auto_watch else {
            return;
        };

        let watched_peer = self.next_watched_peer(cx);
        self.auto_watch = AutoWatch::Active { watched_peer };

        if let Some(peer_id) = watched_peer {
            self.open_shared_screen(peer_id, window, cx);
        }
    }

    pub fn activate_item(
        &mut self,
        item: &dyn ItemHandle,
        activate_pane: bool,
        focus_item: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let result = self.panes.iter().find_map(|pane| {
            pane.read(cx)
                .index_for_item(item)
                .map(|ix| (pane.clone(), ix))
        });
        if let Some((pane, ix)) = result {
            pane.update(cx, |pane, cx| {
                pane.activate_item(ix, activate_pane, focus_item, window, cx)
            });
            true
        } else {
            false
        }
    }

    fn activate_pane_at_index(
        &mut self,
        action: &ActivatePane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panes = self.focusable_center_panes(cx);
        if let Some(pane) = panes.get(action.0).map(|p| (*p).clone()) {
            window.focus(&pane.focus_handle(cx), cx);
        } else {
            self.split_and_clone(self.active_pane.clone(), SplitDirection::Right, window, cx)
                .detach();
        }
    }

    fn move_item_to_pane_at_index(
        &mut self,
        action: &MoveItemToPane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panes = self.center.panes();
        let destination = match panes.get(action.destination) {
            Some(&destination) => destination.clone(),
            None => {
                if !action.clone && self.active_pane.read(cx).items_len() < 2 {
                    return;
                }
                let direction = SplitDirection::Right;
                let split_off_pane = self
                    .find_pane_in_direction(direction, cx)
                    .unwrap_or_else(|| self.active_pane.clone());
                let new_pane = self.add_pane(window, cx);
                self.center.split(&split_off_pane, &new_pane, direction, cx);
                new_pane
            }
        };

        if action.clone {
            if self
                .active_pane
                .read(cx)
                .active_item()
                .is_some_and(|item| item.can_split(cx))
            {
                clone_active_item(
                    self.database_id(),
                    &self.active_pane,
                    &destination,
                    action.focus,
                    window,
                    cx,
                );
                return;
            }
        }
        move_active_item(
            &self.active_pane,
            &destination,
            action.focus,
            true,
            window,
            cx,
        )
    }

    /// Panes a user can move focus to: a hidden scene slot renders nothing.
    fn focusable_center_panes(&self, cx: &App) -> Vec<&Entity<Pane>> {
        self.center
            .panes()
            .into_iter()
            .filter(|pane| **pane == self.active_pane || !pane.read(cx).is_collapsed())
            .collect()
    }

    pub fn activate_next_pane(&mut self, window: &mut Window, cx: &mut App) {
        let panes = self.focusable_center_panes(cx);
        if let Some(ix) = panes.iter().position(|pane| **pane == self.active_pane) {
            let next_ix = (ix + 1) % panes.len();
            let next_pane = panes[next_ix].clone();
            window.focus(&next_pane.focus_handle(cx), cx);
        }
    }

    pub fn activate_previous_pane(&mut self, window: &mut Window, cx: &mut App) {
        let panes = self.focusable_center_panes(cx);
        if let Some(ix) = panes.iter().position(|pane| **pane == self.active_pane) {
            let prev_ix = cmp::min(ix.wrapping_sub(1), panes.len() - 1);
            let prev_pane = panes[prev_ix].clone();
            window.focus(&prev_pane.focus_handle(cx), cx);
        }
    }

    pub fn activate_last_pane(&mut self, window: &mut Window, cx: &mut App) {
        let last_pane = self.center.last_pane();
        window.focus(&last_pane.focus_handle(cx), cx);
    }

    pub fn activate_pane_in_direction(
        &mut self,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut App,
    ) {
        use ActivateInDirectionTarget as Target;
        enum Origin {
            Sidebar,
            LeftDock,
            RightDock,
            BottomDock,
            Center,
        }

        let origin: Origin = if self
            .sidebar_focus_handle
            .as_ref()
            .is_some_and(|h| h.contains_focused(window, cx))
        {
            Origin::Sidebar
        } else {
            [
                (&self.left_dock, Origin::LeftDock),
                (&self.right_dock, Origin::RightDock),
                (&self.bottom_dock, Origin::BottomDock),
            ]
            .into_iter()
            .find_map(|(dock, origin)| {
                if dock.focus_handle(cx).contains_focused(window, cx) && dock.read(cx).is_open() {
                    Some(origin)
                } else {
                    None
                }
            })
            .unwrap_or(Origin::Center)
        };

        let get_last_active_pane = || {
            let pane = self
                .last_active_center_pane
                .clone()
                .unwrap_or_else(|| {
                    self.panes
                        .first()
                        .expect("There must be an active pane")
                        .downgrade()
                })
                .upgrade()?;
            (pane.read(cx).items_len() != 0).then_some(pane)
        };

        let try_dock =
            |dock: &Entity<Dock>| dock.read(cx).is_open().then(|| Target::Dock(dock.clone()));

        let sidebar_target = self
            .sidebar_focus_handle
            .as_ref()
            .map(|h| Target::Sidebar(h.clone()));

        let sidebar_on_right = self
            .multi_workspace
            .as_ref()
            .and_then(|mw| mw.upgrade())
            .map_or(false, |mw| {
                mw.read(cx).sidebar_side(cx) == SidebarSide::Right
            });

        let away_from_sidebar = if sidebar_on_right {
            SplitDirection::Left
        } else {
            SplitDirection::Right
        };

        let (near_dock, far_dock) = if sidebar_on_right {
            (&self.right_dock, &self.left_dock)
        } else {
            (&self.left_dock, &self.right_dock)
        };

        let target = match (origin, direction) {
            (Origin::Sidebar, dir) if dir == away_from_sidebar => try_dock(near_dock)
                .or_else(|| get_last_active_pane().map(Target::Pane))
                .or_else(|| try_dock(&self.bottom_dock))
                .or_else(|| try_dock(far_dock)),

            (Origin::Sidebar, _) => None,

            // We're in the center, so we first try to go to a different pane,
            // otherwise try to go to a dock.
            (Origin::Center, direction) => {
                if let Some(pane) = self.find_pane_in_direction(direction, cx) {
                    Some(Target::Pane(pane))
                } else {
                    match direction {
                        SplitDirection::Up => None,
                        SplitDirection::Down => try_dock(&self.bottom_dock),
                        SplitDirection::Left => {
                            let dock_target = try_dock(&self.left_dock);
                            if sidebar_on_right {
                                dock_target
                            } else {
                                dock_target.or(sidebar_target)
                            }
                        }
                        SplitDirection::Right => {
                            let dock_target = try_dock(&self.right_dock);
                            if sidebar_on_right {
                                dock_target.or(sidebar_target)
                            } else {
                                dock_target
                            }
                        }
                    }
                }
            }

            (Origin::LeftDock, SplitDirection::Right) => {
                if let Some(last_active_pane) = get_last_active_pane() {
                    Some(Target::Pane(last_active_pane))
                } else {
                    try_dock(&self.bottom_dock).or_else(|| try_dock(&self.right_dock))
                }
            }

            (Origin::LeftDock, SplitDirection::Left) => {
                if sidebar_on_right {
                    None
                } else {
                    sidebar_target
                }
            }

            (Origin::LeftDock, SplitDirection::Down)
            | (Origin::RightDock, SplitDirection::Down) => try_dock(&self.bottom_dock),

            (Origin::BottomDock, SplitDirection::Up) => get_last_active_pane().map(Target::Pane),
            (Origin::BottomDock, SplitDirection::Left) => {
                let dock_target = try_dock(&self.left_dock);
                if sidebar_on_right {
                    dock_target
                } else {
                    dock_target.or(sidebar_target)
                }
            }
            (Origin::BottomDock, SplitDirection::Right) => {
                let dock_target = try_dock(&self.right_dock);
                if sidebar_on_right {
                    dock_target.or(sidebar_target)
                } else {
                    dock_target
                }
            }

            (Origin::RightDock, SplitDirection::Left) => {
                if let Some(last_active_pane) = get_last_active_pane() {
                    Some(Target::Pane(last_active_pane))
                } else {
                    try_dock(&self.bottom_dock).or_else(|| try_dock(&self.left_dock))
                }
            }

            (Origin::RightDock, SplitDirection::Right) => {
                if sidebar_on_right {
                    sidebar_target
                } else {
                    None
                }
            }

            _ => None,
        };

        match target {
            Some(ActivateInDirectionTarget::Pane(pane)) => {
                let pane = pane.read(cx);
                if let Some(item) = pane.active_item() {
                    item.item_focus_handle(cx).focus(window, cx);
                } else {
                    log::error!(
                        "Could not find a focus target when in switching focus in {direction} direction for a pane",
                    );
                }
            }
            Some(ActivateInDirectionTarget::Dock(dock)) => {
                // Defer this to avoid a panic when the dock's active panel is already on the stack.
                window.defer(cx, move |window, cx| {
                    let dock = dock.read(cx);
                    if let Some(panel) = dock.active_panel() {
                        panel.activation_focus_handle(cx).focus(window, cx);
                    } else {
                        log::error!("Could not find a focus target when in switching focus in {direction} direction for a {:?} dock", dock.position());
                    }
                })
            }
            Some(ActivateInDirectionTarget::Sidebar(focus_handle)) => {
                focus_handle.focus(window, cx);
            }
            None => {}
        }
    }

    pub fn move_item_to_pane_in_direction(
        &mut self,
        action: &MoveItemToPaneInDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let destination = match self.find_pane_in_direction(action.direction, cx) {
            Some(destination) => destination,
            None => {
                if !action.clone && self.active_pane.read(cx).items_len() < 2 {
                    return;
                }
                let new_pane = self.add_pane(window, cx);
                self.center
                    .split(&self.active_pane, &new_pane, action.direction, cx);
                new_pane
            }
        };

        if action.clone {
            if self
                .active_pane
                .read(cx)
                .active_item()
                .is_some_and(|item| item.can_split(cx))
            {
                clone_active_item(
                    self.database_id(),
                    &self.active_pane,
                    &destination,
                    action.focus,
                    window,
                    cx,
                );
                return;
            }
        }
        move_active_item(
            &self.active_pane,
            &destination,
            action.focus,
            true,
            window,
            cx,
        );
    }

    pub fn bounding_box_for_pane(&self, pane: &Entity<Pane>) -> Option<Bounds<Pixels>> {
        self.center.bounding_box_for_pane(pane)
    }

    pub fn find_pane_in_direction(
        &mut self,
        direction: SplitDirection,
        cx: &App,
    ) -> Option<Entity<Pane>> {
        self.center
            .find_pane_in_direction(&self.active_pane, direction, cx)
            .cloned()
    }

    pub fn swap_pane_in_direction(&mut self, direction: SplitDirection, cx: &mut Context<Self>) {
        if let Some(to) = self.find_pane_in_direction(direction, cx) {
            self.center.swap(&self.active_pane, &to, cx);
            cx.notify();
        }
    }

    pub fn move_pane_to_border(&mut self, direction: SplitDirection, cx: &mut Context<Self>) {
        if self
            .center
            .move_to_border(&self.active_pane, direction, cx)
            .unwrap()
        {
            cx.notify();
        }
    }

    pub fn resize_pane(
        &mut self,
        axis: gpui::Axis,
        amount: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let docks = self.all_docks();
        let active_dock = docks
            .into_iter()
            .find(|dock| dock.focus_handle(cx).contains_focused(window, cx));

        if let Some(dock_entity) = active_dock {
            let dock = dock_entity.read(cx);
            let Some(panel_size) = self.dock_size(&dock, window, cx) else {
                return;
            };
            match dock.position() {
                DockPosition::Left => self.resize_left_dock(panel_size + amount, window, cx),
                DockPosition::Bottom => self.resize_bottom_dock(panel_size + amount, window, cx),
                DockPosition::Devices => self.resize_devices_dock(panel_size + amount, window, cx),
                DockPosition::Right => self.resize_right_dock(panel_size + amount, window, cx),
            }
        } else {
            self.center
                .resize(&self.active_pane, axis, amount, &self.bounds, cx);
        }
        cx.notify();
    }

    pub fn reset_pane_sizes(&mut self, cx: &mut Context<Self>) {
        self.center.reset_pane_sizes(cx);
        cx.notify();
    }

    fn handle_pane_focused(
        &mut self,
        pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.flush_deferred_saves(window, cx);

        // This is explicitly hoisted out of the following check for pane identity as
        // terminal panel panes are not registered as a center panes.
        self.status_bar.update(cx, |status_bar, cx| {
            status_bar.set_active_pane(&pane, window, cx);
        });
        if self.active_pane != pane {
            self.set_active_pane(&pane, window, cx);
        }

        if self.last_active_center_pane.is_none() && !pane.read(cx).hosts_panels {
            self.last_active_center_pane = Some(pane.downgrade());
        }

        // If this pane is in a dock, preserve that dock when dismissing zoomed items.
        // This prevents the dock from closing when focus events fire during window activation.
        // We also preserve any dock whose active panel itself has focus — this covers
        // panels like AgentPanel that don't implement `pane()` but can still be zoomed.
        let dock_to_preserve = self.all_docks().iter().find_map(|dock| {
            let dock_read = dock.read(cx);
            if let Some(panel) = dock_read.active_panel() {
                if panel.pane(cx).is_some_and(|dock_pane| dock_pane == pane)
                    || panel.panel_focus_handle(cx).contains_focused(window, cx)
                {
                    return Some(dock_read.position());
                }
            }
            None
        });

        if let Some(maximized) = &self.maximized_pane {
            let is_center_pane = self.panes.contains(&pane);
            if is_center_pane && maximized.upgrade().as_ref() != Some(&pane) {
                self.maximized_pane = None;
            }
        }

        self.dismiss_zoomed_items_to_reveal(dock_to_preserve, window, cx);
        if pane.read(cx).is_zoomed() {
            self.zoomed = Some(pane.downgrade().into());
        } else {
            self.zoomed = None;
        }
        self.zoomed_position = None;
        cx.emit(Event::ZoomChanged);
        self.update_active_view_for_followers(window, cx);
        pane.update(cx, |pane, _| {
            pane.track_alternate_file_items();
        });

        cx.notify();
    }

    fn set_active_pane(
        &mut self,
        pane: &Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_pane = pane.clone();
        self.active_item_path_changed(true, window, cx);
        if !pane.read(cx).hosts_panels {
            self.last_active_center_pane = Some(pane.downgrade());
        }
    }

    fn handle_panel_focused(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.flush_deferred_saves(window, cx);
        self.update_active_view_for_followers(window, cx);
    }

    fn flush_deferred_saves(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let deferred = std::mem::take(&mut self.deferred_save_items);
        for weak_item in deferred {
            let Some(item) = weak_item.upgrade() else {
                continue;
            };
            // Skip if focus returned to this item
            let focus_handle = item.item_focus_handle(cx);
            if focus_handle.contains_focused(window, cx) {
                continue;
            }
            Pane::autosave_item(item.as_ref(), self.project.clone(), window, cx)
                .detach_and_log_err(cx);
        }
    }

    fn handle_pane_event(
        &mut self,
        pane: &Entity<Pane>,
        event: &pane::Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut serialize_workspace = true;
        match event {
            pane::Event::AddItem { item } => {
                // Many views open a file or a diff in "the active pane", which in a scene is
                // the slot of the panel that asked for it (the agent, the git panel).
                // A panel's slot holds panels only, so the item moves on to where it
                // belongs.
                if self.in_scene()
                    && pane.read(cx).hosts_panels
                    && !panel_item::PanelItemRegistry::is_panel_item(&item.to_any_view(), cx)
                    && pane.read(cx).index_for_item_id(item.item_id()).is_some()
                {
                    let target = self.scene_target_for_item(item.as_ref(), cx);
                    if &target != pane {
                        let had_focus = item.item_focus_handle(cx).contains_focused(window, cx);
                        pane.update(cx, |pane, cx| {
                            pane.remove_item(item.item_id(), false, false, window, cx);
                        });
                        self.reveal_scene_slot(&target, window, cx);
                        target.update(cx, |target, cx| {
                            target.add_item(item.boxed_clone(), true, had_focus, None, window, cx);
                        });
                        return;
                    }
                }
                item.added_to_pane(self, pane.clone(), window, cx);
                cx.emit(Event::ItemAdded {
                    item: item.boxed_clone(),
                });
            }
            pane::Event::Split { direction, mode } => {
                match mode {
                    SplitMode::ClonePane => {
                        self.split_and_clone(pane.clone(), *direction, window, cx)
                            .detach();
                    }
                    SplitMode::EmptyPane => {
                        self.split_pane(pane.clone(), *direction, window, cx);
                    }
                    SplitMode::MovePane => {
                        self.split_and_move(pane.clone(), *direction, window, cx);
                    }
                };
            }
            pane::Event::JoinIntoNext => {
                self.join_pane_into_next(pane.clone(), window, cx);
            }
            pane::Event::JoinAll => {
                self.join_all_panes(window, cx);
            }
            pane::Event::Remove { focus_on_pane } => {
                self.remove_pane(pane.clone(), focus_on_pane.clone(), window, cx);
            }
            pane::Event::ActivateItem {
                local,
                focus_changed,
            } => {
                window.invalidate_character_coordinates();

                pane.update(cx, |pane, _| {
                    pane.track_alternate_file_items();
                });
                if *local {
                    self.unfollow_in_pane(pane, window, cx);
                }
                serialize_workspace = *focus_changed || pane != self.active_pane();
                if pane == self.active_pane() {
                    self.active_item_path_changed(*focus_changed, window, cx);
                    self.update_active_view_for_followers(window, cx);
                } else if *local {
                    self.set_active_pane(pane, window, cx);
                }
            }
            pane::Event::UserSavedItem { item, save_intent } => {
                cx.emit(Event::UserSavedItem {
                    pane: pane.downgrade(),
                    item: item.boxed_clone(),
                    save_intent: *save_intent,
                });
                serialize_workspace = false;
            }
            pane::Event::ChangeItemTitle => {
                if *pane == self.active_pane {
                    self.active_item_path_changed(false, window, cx);
                    cx.notify();
                }
                serialize_workspace = false;
            }
            pane::Event::RemovedItem { item } => {
                if item
                    .project_path(cx)
                    .is_some_and(|path| self.is_deleted_history_path(&path, cx))
                    || item
                        .downcast::<InvalidItemView>()
                        .is_some_and(|view| view.read(cx).has_deleted_file(cx))
                {
                    pane.update(cx, |pane, _| {
                        pane.nav_history_mut().remove_item(item.item_id())
                    });
                }
                cx.emit(Event::ActiveItemChanged);
                self.update_window_edited(window, cx);
                if let hash_map::Entry::Occupied(entry) = self.panes_by_item.entry(item.item_id())
                    && entry.get().entity_id() == pane.entity_id()
                {
                    entry.remove();
                }
                cx.emit(Event::ItemRemoved {
                    item_id: item.item_id(),
                });
                if self.in_scene()
                    && pane.read(cx).scene_documents
                    && pane.read(cx).items_len() == 0
                {
                    let had_focus = pane.read(cx).has_focus(window, cx);
                    self.set_slot_collapsed(pane, true, window, cx);
                    if had_focus || self.active_pane == *pane {
                        self.focus_center_pane(window, cx);
                    }
                }
            }
            pane::Event::Focus => {
                window.invalidate_character_coordinates();
                self.handle_pane_focused(pane.clone(), window, cx);
            }
            pane::Event::ZoomIn => {
                if *pane == self.active_pane {
                    self.maximized_pane = None;
                    pane.update(cx, |pane, cx| pane.set_zoomed(true, cx));
                    if pane.read(cx).has_focus(window, cx) {
                        self.zoomed = Some(pane.downgrade().into());
                        self.zoomed_position = None;
                        cx.emit(Event::ZoomChanged);
                    }
                    cx.notify();
                }
            }
            pane::Event::ZoomOut => {
                pane.update(cx, |pane, cx| pane.set_zoomed(false, cx));
                if self.zoomed_position.is_none() {
                    self.zoomed = None;
                    cx.emit(Event::ZoomChanged);
                }
                cx.notify();
            }
            pane::Event::ItemPinned | pane::Event::ItemUnpinned => {}
        }

        if serialize_workspace {
            self.serialize_workspace(window, cx);
        }
    }

    pub fn unfollow_in_pane(
        &mut self,
        pane: &Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Option<CollaboratorId> {
        let leader_id = self.leader_for_pane(pane)?;
        self.unfollow(leader_id, window, cx);
        Some(leader_id)
    }

    pub fn split_pane(
        &mut self,
        pane_to_split: Entity<Pane>,
        split_direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Pane> {
        let new_pane = self.add_pane(window, cx);
        // Both halves of a split are the same slot, so new content keeps routing there;
        // which half receives it is then decided by focus.
        let inherited_kinds = pane_to_split.read(cx).accepts_kinds().to_vec();
        if !inherited_kinds.is_empty() {
            new_pane.update(cx, |new_pane, cx| {
                new_pane.set_accepts_kinds(inherited_kinds, cx);
            });
        }
        self.center
            .split(&pane_to_split, &new_pane, split_direction, cx);
        cx.notify();
        new_pane
    }

    pub fn split_and_move(
        &mut self,
        pane: Entity<Pane>,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = pane.update(cx, |pane, cx| pane.take_active_item(window, cx)) else {
            return;
        };
        let new_pane = self.add_pane(window, cx);
        new_pane.update(cx, |pane, cx| {
            pane.add_item(item, true, true, None, window, cx)
        });
        self.center.split(&pane, &new_pane, direction, cx);
        cx.notify();
    }

    pub fn split_and_clone(
        &mut self,
        pane: Entity<Pane>,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Pane>>> {
        let Some(item) = pane.read(cx).active_item() else {
            return Task::ready(None);
        };
        if !item.can_split(cx) {
            return Task::ready(None);
        }
        let task = item.clone_on_split(self.database_id(), window, cx);
        cx.spawn_in(window, async move |this, cx| {
            if let Some(clone) = task.await {
                this.update_in(cx, |this, window, cx| {
                    let new_pane = this.add_pane(window, cx);
                    let nav_history = pane.read(cx).fork_nav_history();
                    new_pane.update(cx, |pane, cx| {
                        pane.set_nav_history(nav_history, cx);
                        pane.add_item(clone, true, true, None, window, cx)
                    });
                    this.center.split(&pane, &new_pane, direction, cx);
                    cx.notify();
                    new_pane
                })
                .ok()
            } else {
                None
            }
        })
    }

    pub fn join_all_panes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active_item = self.active_pane.read(cx).active_item();
        for pane in &self.panes {
            join_pane_into_active(&self.active_pane, pane, window, cx);
        }
        if let Some(active_item) = active_item {
            self.activate_item(active_item.as_ref(), true, true, window, cx);
        }
        cx.notify();
    }

    pub fn join_pane_into_next(
        &mut self,
        pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next_pane = self
            .find_pane_in_direction(SplitDirection::Right, cx)
            .or_else(|| self.find_pane_in_direction(SplitDirection::Down, cx))
            .or_else(|| self.find_pane_in_direction(SplitDirection::Left, cx))
            .or_else(|| self.find_pane_in_direction(SplitDirection::Up, cx));
        let Some(next_pane) = next_pane else {
            return;
        };
        move_all_items(&pane, &next_pane, window, cx);
        cx.notify();
    }

    fn remove_pane(
        &mut self,
        pane: Entity<Pane>,
        focus_on: Option<Entity<Pane>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A pane can emit its removal after a scene change already took it out of the
        // tree; that is not a reason to bring the window down.
        let removed = match self.center.remove(&pane, cx) {
            Ok(removed) => removed,
            Err(_) => {
                if self.panes.contains(&pane) {
                    self.force_remove_pane(&pane, &focus_on, window, cx);
                }
                return;
            }
        };
        if removed {
            if self
                .maximized_pane
                .as_ref()
                .and_then(|weak| weak.upgrade())
                .as_ref()
                == Some(&pane)
            {
                self.maximized_pane = None;
            }
            self.force_remove_pane(&pane, &focus_on, window, cx);
            self.unfollow_in_pane(&pane, window, cx);
            self.last_leaders_by_pane.remove(&pane.downgrade());
            for removed_item in pane.read(cx).items() {
                self.panes_by_item.remove(&removed_item.item_id());
            }

            cx.notify();
        } else {
            self.active_item_path_changed(true, window, cx);
        }
        cx.emit(Event::PaneRemoved);
    }

    pub fn panes_mut(&mut self) -> &mut [Entity<Pane>] {
        &mut self.panes
    }

    pub fn center_group(&self) -> &PaneGroup {
        &self.center
    }

    /// Dumps the pane tree, slot declarations and panel bookkeeping.
    ///
    /// Layout problems are hard to read off the screen — two renderings of one panel look
    /// the same whether the panel has two tabs or two panes — so this reports the state
    /// that decides it.
    pub fn dump_layout(&self, cx: &App) -> String {
        use std::fmt::Write as _;

        fn dump_member(
            member: &Member,
            depth: usize,
            panes_in_tree: &mut Vec<EntityId>,
            output: &mut String,
            cx: &App,
        ) {
            let indent = "  ".repeat(depth);
            match member {
                Member::Axis(axis) => {
                    let flexes = axis.flexes.lock().clone();
                    let _ = writeln!(
                        output,
                        "{indent}Axis {:?} ({} members, flexes {:?})",
                        axis.axis,
                        axis.members.len(),
                        flexes
                            .iter()
                            .map(|f| (f * 100.).round() / 100.)
                            .collect::<Vec<_>>()
                    );
                    for child in &axis.members {
                        dump_member(child, depth + 1, panes_in_tree, output, cx);
                    }
                }
                Member::Pane(pane) => {
                    panes_in_tree.push(pane.entity_id());
                    let pane_read = pane.read(cx);
                    let kinds = pane_read
                        .accepts_kinds()
                        .iter()
                        .map(|kind| kind.as_str())
                        .collect::<Vec<_>>();
                    let _ = writeln!(
                        output,
                        "{indent}Pane {:?} kinds={kinds:?} hosts_panels={} collapsed={} items={}",
                        pane.entity_id(),
                        pane_read.hosts_panels,
                        pane_read.is_collapsed(),
                        pane_read.items_len(),
                    );
                    for item in pane_read.items() {
                        let serialized = item
                            .to_serializable_item_handle(cx)
                            .map(|handle| handle.serialized_item_kind().to_owned())
                            .unwrap_or_else(|| "(not serializable)".to_owned());
                        let kind = item
                            .content_kind(cx)
                            .map(|kind| kind.as_str().to_owned())
                            .unwrap_or_else(|| "-".to_owned());
                        let _ = writeln!(
                            output,
                            "{indent}  item {:?} serialized={serialized} content_kind={kind}",
                            item.item_id()
                        );
                    }
                }
            }
        }

        let mut output = String::new();
        let _ = writeln!(
            output,
            "scene: {:?}  |  panes: {}",
            self.active_scene,
            self.panes.len()
        );

        let _ = writeln!(output, "\nPane tree:");
        let mut panes_in_tree = Vec::new();
        dump_member(&self.center.root, 1, &mut panes_in_tree, &mut output, cx);

        // A pane the workspace still owns but the tree does not contain is invisible yet
        // alive, which is the shape a duplicated panel leaves behind.
        let orphans = self
            .panes
            .iter()
            .filter(|pane| !panes_in_tree.contains(&pane.entity_id()))
            .collect::<Vec<_>>();
        let _ = writeln!(output, "\nPanes not in the tree: {}", orphans.len());
        for pane in orphans {
            let _ = writeln!(
                output,
                "  Pane {:?} items={}",
                pane.entity_id(),
                pane.read(cx).items_len()
            );
        }

        let _ = writeln!(output, "\nRegistered panels: {}", self.panels.len());
        for panel in &self.panels {
            let tab = self
                .existing_panel_item(panel.panel_id(), cx)
                .map(|(pane, item)| {
                    format!("pane {:?} item {:?}", pane.entity_id(), item.item_id())
                });
            let _ = writeln!(
                output,
                "  {} ({:?}) hosted_kind={:?} tab={:?}",
                panel.persistent_name(),
                panel.panel_id(),
                panel.hosted_content_kind(cx).map(|k| k.as_str().to_owned()),
                tab,
            );
        }

        let _ = writeln!(
            output,
            "\npanel_items_by_panel: {:?}",
            self.panel_items_by_panel
        );

        output
    }

    pub fn panes(&self) -> &[Entity<Pane>] {
        &self.panes
    }

    pub fn set_center(&mut self, group: PaneGroup, _window: &mut Window, cx: &mut Context<Self>) {
        self.center = group;
        if let Some(first_pane) = self.center.panes().into_iter().next().cloned() {
            self.active_pane = first_pane;
        }
        cx.notify();
    }

    pub fn active_pane(&self) -> &Entity<Pane> {
        &self.active_pane
    }

    pub fn focused_pane(&self, window: &Window, cx: &App) -> Entity<Pane> {
        for dock in self.all_docks() {
            // A zoomed panel renders outside its dock.
            if let Some(panel) = dock.read(cx).active_panel()
                && panel.panel_focus_handle(cx).contains_focused(window, cx)
                && let Some(pane) = panel.pane(cx)
            {
                return pane;
            }
        }
        self.active_pane().clone()
    }

    pub fn adjacent_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<Pane> {
        self.adjacent_pane_of(&self.active_pane.clone(), window, cx)
    }

    pub fn adjacent_pane_of(
        &mut self,
        origin: &Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Pane> {
        self.center
            .find_pane_in_direction(origin, SplitDirection::Right, cx)
            .cloned()
            .unwrap_or_else(|| self.split_pane(origin.clone(), SplitDirection::Right, window, cx))
    }

    pub fn pane_for(&self, handle: &dyn ItemHandle) -> Option<Entity<Pane>> {
        self.pane_for_item_id(handle.item_id())
    }

    pub fn pane_for_item_id(&self, item_id: EntityId) -> Option<Entity<Pane>> {
        let weak_pane = self.panes_by_item.get(&item_id)?;
        weak_pane.upgrade()
    }

    pub fn pane_for_entity_id(&self, entity_id: EntityId) -> Option<Entity<Pane>> {
        self.panes
            .iter()
            .find(|pane| pane.entity_id() == entity_id)
            .cloned()
    }

    fn collaborator_left(&mut self, peer_id: PeerId, window: &mut Window, cx: &mut Context<Self>) {
        self.follower_states.retain(|leader_id, state| {
            if *leader_id == CollaboratorId::PeerId(peer_id) {
                for item in state.items_by_leader_view_id.values() {
                    item.view.set_leader_id(None, window, cx);
                }
                false
            } else {
                true
            }
        });
        cx.notify();
    }

    pub fn start_following(
        &mut self,
        leader_id: impl Into<CollaboratorId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let leader_id = leader_id.into();
        let pane = self.active_pane().clone();

        self.last_leaders_by_pane
            .insert(pane.downgrade(), leader_id);
        self.unfollow(leader_id, window, cx);
        self.unfollow_in_pane(&pane, window, cx);
        self.auto_watch = AutoWatch::Off;
        self.follower_states.insert(
            leader_id,
            FollowerState {
                center_pane: pane.clone(),
                dock_pane: None,
                active_view_id: None,
                items_by_leader_view_id: Default::default(),
            },
        );
        cx.notify();

        match leader_id {
            CollaboratorId::PeerId(leader_peer_id) => {
                let room_id = self.active_call()?.room_id(cx)?;
                let project_id = self.project.read(cx).remote_id();
                let request = self.app_state.client.request(proto::Follow {
                    room_id,
                    project_id,
                    leader_id: Some(leader_peer_id),
                });

                Some(cx.spawn_in(window, async move |this, cx| {
                    let response = request.await?;
                    this.update(cx, |this, _| {
                        let state = this
                            .follower_states
                            .get_mut(&leader_id)
                            .context("following interrupted")?;
                        state.active_view_id = response
                            .active_view
                            .as_ref()
                            .and_then(|view| ViewId::from_proto(view.id?).ok());
                        anyhow::Ok(())
                    })??;
                    if let Some(view) = response.active_view {
                        Self::add_view_from_leader(this.clone(), leader_peer_id, &view, cx).await?;
                    }
                    this.update_in(cx, |this, window, cx| {
                        this.leader_updated(leader_id, window, cx)
                    })?;
                    Ok(())
                }))
            }
            CollaboratorId::Agent => {
                self.leader_updated(leader_id, window, cx)?;
                Some(Task::ready(Ok(())))
            }
        }
    }

    pub fn follow_next_collaborator(
        &mut self,
        _: &FollowNextCollaborator,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let collaborators = self.project.read(cx).collaborators();
        let next_leader_id = if let Some(leader_id) = self.leader_for_pane(&self.active_pane) {
            let mut collaborators = collaborators.keys().copied();
            for peer_id in collaborators.by_ref() {
                if CollaboratorId::PeerId(peer_id) == leader_id {
                    break;
                }
            }
            collaborators.next().map(CollaboratorId::PeerId)
        } else if let Some(last_leader_id) =
            self.last_leaders_by_pane.get(&self.active_pane.downgrade())
        {
            match last_leader_id {
                CollaboratorId::PeerId(peer_id) => {
                    if collaborators.contains_key(peer_id) {
                        Some(*last_leader_id)
                    } else {
                        None
                    }
                }
                CollaboratorId::Agent => Some(CollaboratorId::Agent),
            }
        } else {
            None
        };

        let pane = self.active_pane.clone();
        let Some(leader_id) = next_leader_id.or_else(|| {
            Some(CollaboratorId::PeerId(
                collaborators.keys().copied().next()?,
            ))
        }) else {
            return;
        };
        if self.unfollow_in_pane(&pane, window, cx) == Some(leader_id) {
            return;
        }
        if let Some(task) = self.start_following(leader_id, window, cx) {
            task.detach_and_log_err(cx)
        }
    }

    pub fn follow(
        &mut self,
        leader_id: impl Into<CollaboratorId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let leader_id = leader_id.into();

        if let CollaboratorId::PeerId(peer_id) = leader_id {
            let Some(active_call) = GlobalAnyActiveCall::try_global(cx) else {
                return;
            };
            let Some(remote_participant) =
                active_call.0.remote_participant_for_peer_id(peer_id, cx)
            else {
                return;
            };

            let project = self.project.read(cx);

            let other_project_id = match remote_participant.location {
                ParticipantLocation::External => None,
                ParticipantLocation::UnsharedProject => None,
                ParticipantLocation::SharedProject { project_id } => {
                    if Some(project_id) == project.remote_id() {
                        None
                    } else {
                        Some(project_id)
                    }
                }
            };

            // if they are active in another project, follow there.
            if let Some(project_id) = other_project_id {
                let app_state = self.app_state.clone();
                crate::join_in_room_project(
                    project_id,
                    remote_participant.user.legacy_id,
                    app_state,
                    cx,
                )
                .detach_and_prompt_err(
                    "Failed to join project",
                    window,
                    cx,
                    |error, _, _| Some(format!("{error:#}")),
                );
            }
        }

        // if you're already following, find the right pane and focus it.
        if let Some(follower_state) = self.follower_states.get(&leader_id) {
            window.focus(&follower_state.pane().focus_handle(cx), cx);

            return;
        }

        // Otherwise, follow.
        if let Some(task) = self.start_following(leader_id, window, cx) {
            task.detach_and_log_err(cx)
        }
    }

    pub fn unfollow(
        &mut self,
        leader_id: impl Into<CollaboratorId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        cx.notify();

        let leader_id = leader_id.into();
        let state = self.follower_states.remove(&leader_id)?;
        for (_, item) in state.items_by_leader_view_id {
            item.view.set_leader_id(None, window, cx);
        }

        if let CollaboratorId::PeerId(leader_peer_id) = leader_id {
            let project_id = self.project.read(cx).remote_id();
            let room_id = self.active_call()?.room_id(cx)?;
            self.app_state
                .client
                .send(proto::Unfollow {
                    room_id,
                    project_id,
                    leader_id: Some(leader_peer_id),
                })
                .log_err();
        }

        Some(())
    }

    pub fn is_being_followed(&self, id: impl Into<CollaboratorId>) -> bool {
        self.follower_states.contains_key(&id.into())
    }

    pub(crate) fn active_item_path_changed(
        &mut self,
        focus_changed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.emit(Event::ActiveItemChanged);
        let active_entry = self.active_project_path(cx);
        let active_project_path_changed =
            self.last_active_project_path.as_ref() != active_entry.as_ref();
        self.project.update(cx, |project, cx| {
            project.set_active_path(active_entry.clone(), cx)
        });

        // Infer the active repository only from singleton items.
        // A multibuffer's active path represents the cursor's location within
        // an aggregate view, so we assume it's not the user's intent to switch
        // repositories.
        if focus_changed
            && let Some(project_path) = &active_entry
            && self
                .active_item(cx)
                .is_some_and(|item| item.buffer_kind(cx) == ItemBufferKind::Singleton)
        {
            let git_store_entity = self.project.read(cx).git_store().clone();
            git_store_entity.update(cx, |git_store, cx| {
                git_store.set_active_repo_for_path(project_path, cx);
            });
        }

        if active_project_path_changed {
            match active_entry.as_ref() {
                None => self.last_active_project_path = None,
                Some(path)
                    if !self.is_deleted_history_path(path, cx)
                        && self.remember_navigation_history_path(path, cx) =>
                {
                    self.serialize_workspace(window, cx);
                }
                Some(_) => {}
            }
        }

        self.update_window_title(window, cx);
    }

    /// Whether this workspace may write the platform window's title and edited
    /// indicator.
    ///
    /// In a multi-workspace window several workspaces share one platform
    /// window, so only the active one is allowed to write that chrome —
    /// otherwise a background workspace's project/item events would clobber the
    /// active workspace's title. `MultiWorkspace` publishes the active
    /// workspace's id into the shared `active_workspace_id` cell, which we
    /// simply compare against our own id. A workspace with no shared cell (e.g.
    /// a plain test window) owns its window unconditionally.
    fn owns_window_chrome(&self) -> bool {
        match &self.active_workspace_id {
            Some(active_workspace_id) => active_workspace_id.get() == self.weak_self.entity_id(),
            None => true,
        }
    }

    fn update_window_title(&mut self, window: &mut Window, cx: &mut App) {
        if !self.owns_window_chrome() {
            return;
        }
        self.apply_window_title(window, cx);
    }

    /// Whether the active window-title template references `${branch}`, and so
    /// can be affected by Git repository events.
    fn window_title_needs_branch(&self, cx: &App) -> bool {
        WindowTitleNeeds::from_template(&WorkspaceSettings::get_global(cx).window_title_format)
            .branch
    }

    fn apply_window_title(&mut self, window: &mut Window, cx: &mut App) {
        let project = self.project().read(cx);
        let active_project_path = self.active_item(cx).and_then(|item| item.project_path(cx));
        let settings = WorkspaceSettings::get_global(cx);
        let template = settings.window_title_format.as_str();
        let separator = settings.window_title_separator.as_str();
        let settings_changed = self.last_window_title_settings.as_ref().is_none_or(
            |(last_template, last_separator)| {
                (last_template.as_str(), last_separator.as_str()) != (template, separator)
            },
        );
        if settings_changed {
            self.last_window_title_settings = Some((template.to_string(), separator.to_string()));
        }
        let needs = WindowTitleNeeds::from_template(template);
        let context =
            Self::window_title_context(&project, active_project_path.as_ref(), &needs, cx);
        let mut title = render_window_title_format(template, separator, &context);
        // Keep the normal title when a custom template resolves entirely to
        // empty or unknown placeholders.
        if title.trim().is_empty()
            && let Some(default_template) = cx
                .global::<SettingsStore>()
                .raw_default_settings()
                .workspace
                .window_title_format
                .as_deref()
        {
            let needs = WindowTitleNeeds::from_template(default_template);
            let context =
                Self::window_title_context(&project, active_project_path.as_ref(), &needs, cx);
            title = render_window_title_format(default_template, separator, &context);
        }

        if project.is_via_collab() {
            title.push_str(" ↙");
        } else if project.is_shared() {
            title.push_str(" ↗");
        }

        let document_path = active_project_path
            .as_ref()
            .and_then(|path| project.absolute_path(path, cx));
        window.set_document_path(document_path.as_deref());

        if let Some(last_title) = self.last_window_title.as_ref()
            && &title == last_title
        {
            return;
        }
        window.set_window_title(&title);
        SystemWindowTabController::update_tab_title(
            cx,
            window.window_handle().window_id(),
            SharedString::from(&title),
        );
        self.last_window_title = Some(title);
    }

    fn is_window_edited(&self, cx: &App) -> bool {
        !self.project.read(cx).is_disconnected(cx) && !self.dirty_items.is_empty()
    }

    fn window_title_context(
        project: &Project,
        project_path: Option<&ProjectPath>,
        needs: &WindowTitleNeeds,
        cx: &App,
    ) -> WindowTitleContext {
        let project_name = project_window_title(project, cx);
        let path_style = project.path_style(cx);

        let (file_name, file_path, relative_path, file_stem) = project_path
            .map(|project_path| {
                let file_name = project_path
                    .path
                    .file_name()
                    .map(|file_name| file_name.to_string())
                    .or_else(|| {
                        Some(
                            project
                                .worktree_for_id(project_path.worktree_id, cx)?
                                .read(cx)
                                .root_name_str()
                                .to_string(),
                        )
                    });
                let file_path = if needs.file_path {
                    project
                        .absolute_path(project_path, cx)
                        .map(|path| path.to_string_lossy().into_owned())
                } else {
                    None
                };
                let relative_path = if needs.relative_path {
                    (!project_path.path.as_unix_str().is_empty())
                        .then(|| project_path.path.display(path_style).to_string())
                } else {
                    None
                };
                let file_stem = if needs.file_stem {
                    project_path.path.file_stem().map(|s| s.to_string())
                } else {
                    None
                };
                (file_name, file_path, relative_path, file_stem)
            })
            .unwrap_or((None, None, None, None));

        let remote_options = if needs.remote {
            project.remote_connection_options(cx)
        } else {
            None
        };
        let remote_name = remote_options.map(|o| o.display_name());
        let remote_host = remote_options.map(|o| o.host());

        let branch = if needs.branch {
            project
                .active_repository(cx)
                .and_then(|repo| repo.read(cx).branch.as_ref().map(|b| b.name().to_owned()))
        } else {
            None
        };

        WindowTitleContext {
            project_name,
            file_name,
            file_path,
            relative_path,
            file_stem,
            remote_name,
            remote_host,
            app_name: if needs.app_name {
                ReleaseChannel::try_global(cx)
                    .unwrap_or(ReleaseChannel::Stable)
                    .display_name()
            } else {
                ""
            },
            branch,
        }
    }

    fn update_window_edited(&mut self, window: &mut Window, cx: &mut App) {
        if !self.owns_window_chrome() {
            return;
        }
        let is_edited = self.is_window_edited(cx);
        if is_edited != self.window_edited {
            self.window_edited = is_edited;
            window.set_window_edited(self.window_edited);
        }
    }

    /// Re-applies this workspace's title and edited indicator to the platform
    /// window, bypassing the change-detection caches.
    ///
    /// Several workspaces can share a single platform window (a multi-workspace
    /// window). The `last_window_title`/`window_edited` caches assume the
    /// window's title and edited state reflect *this* workspace, but after the
    /// active workspace changes those values may have been set by a different
    /// workspace. Clearing the caches forces the values to be re-applied so the
    /// window reflects the newly-active workspace.
    ///
    /// This is only ever invoked for the workspace that just became active, so
    /// it writes directly rather than going through `update_window_title` /
    /// `update_window_edited`, whose change-detection caches would otherwise
    /// suppress the write when this workspace's computed title/edited state
    /// matches what *it* last set (even though the shared window currently
    /// shows a different workspace's state).
    pub fn refresh_window_state(&mut self, window: &mut Window, cx: &mut App) {
        self.last_window_title = None;
        self.apply_window_title(window, cx);

        self.window_edited = self.is_window_edited(cx);
        window.set_window_edited(self.window_edited);
    }

    fn update_item_dirty_state(
        &mut self,
        item: &dyn ItemHandle,
        window: &mut Window,
        cx: &mut App,
    ) {
        let is_dirty = item.is_dirty(cx);
        let item_id = item.item_id();
        let was_dirty = self.dirty_items.contains_key(&item_id);
        if is_dirty == was_dirty {
            return;
        }
        if was_dirty {
            self.dirty_items.remove(&item_id);
            self.update_window_edited(window, cx);
            return;
        }

        let workspace = self.weak_handle();
        let Some(window_handle) = window.window_handle().downcast::<MultiWorkspace>() else {
            return;
        };
        let on_release_callback = Box::new(move |cx: &mut App| {
            window_handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            workspace.dirty_items.remove(&item_id);
                            workspace.update_window_edited(window, cx)
                        })
                        .ok();
                })
                .ok();
        });

        let s = item.on_release(cx, on_release_callback);
        self.dirty_items.insert(item_id, s);
        self.update_window_edited(window, cx);
    }

    fn render_notifications(&self, _window: &mut Window, _cx: &mut Context<Self>) -> Option<Div> {
        if self.notifications.is_empty() {
            None
        } else {
            Some(
                div()
                    .absolute()
                    .right_3()
                    .bottom_3()
                    .w_112()
                    .h_full()
                    .flex()
                    .flex_col()
                    .justify_end()
                    .gap_2()
                    .children(
                        self.notifications
                            .iter()
                            .map(|(_, notification)| notification.clone().into_any_element()),
                    ),
            )
        }
    }

    // RPC handlers

    fn active_view_for_follower(
        &self,
        follower_project_id: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<proto::View> {
        let (item, panel_id) = self.active_item_for_followers(window, cx);
        let item = item?;
        let leader_id = self
            .pane_for(&*item)
            .and_then(|pane| self.leader_for_pane(&pane));
        let leader_peer_id = match leader_id {
            Some(CollaboratorId::PeerId(peer_id)) => Some(peer_id),
            Some(CollaboratorId::Agent) | None => None,
        };

        let item_handle = item.to_followable_item_handle(cx)?;
        let id = item_handle.remote_id(&self.app_state.client, window, cx)?;
        let variant = item_handle.to_state_proto(window, cx)?;

        if item_handle.is_project_item(window, cx)
            && (follower_project_id.is_none()
                || follower_project_id != self.project.read(cx).remote_id())
        {
            return None;
        }

        Some(proto::View {
            id: id.to_proto(),
            leader_id: leader_peer_id,
            variant: Some(variant),
            panel_id: panel_id.map(|id| id as i32),
        })
    }

    fn handle_follow(
        &mut self,
        follower_project_id: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> proto::FollowResponse {
        let active_view = self.active_view_for_follower(follower_project_id, window, cx);

        cx.notify();
        proto::FollowResponse {
            views: active_view.iter().cloned().collect(),
            active_view,
        }
    }

    fn handle_update_followers(
        &mut self,
        leader_id: PeerId,
        message: proto::UpdateFollowers,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.leader_updates_tx
            .unbounded_send((leader_id, message))
            .ok();
    }

    async fn process_leader_update(
        this: &WeakEntity<Self>,
        leader_id: PeerId,
        update: proto::UpdateFollowers,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        match update.variant.context("invalid update")? {
            proto::update_followers::Variant::CreateView(view) => {
                let view_id = ViewId::from_proto(view.id.context("invalid view id")?)?;
                let should_add_view = this.update(cx, |this, _| {
                    if let Some(state) = this.follower_states.get_mut(&leader_id.into()) {
                        anyhow::Ok(!state.items_by_leader_view_id.contains_key(&view_id))
                    } else {
                        anyhow::Ok(false)
                    }
                })??;

                if should_add_view {
                    Self::add_view_from_leader(this.clone(), leader_id, &view, cx).await?
                }
            }
            proto::update_followers::Variant::UpdateActiveView(update_active_view) => {
                let should_add_view = this.update(cx, |this, _| {
                    if let Some(state) = this.follower_states.get_mut(&leader_id.into()) {
                        state.active_view_id = update_active_view
                            .view
                            .as_ref()
                            .and_then(|view| ViewId::from_proto(view.id?).ok());

                        if state.active_view_id.is_some_and(|view_id| {
                            !state.items_by_leader_view_id.contains_key(&view_id)
                        }) {
                            anyhow::Ok(true)
                        } else {
                            anyhow::Ok(false)
                        }
                    } else {
                        anyhow::Ok(false)
                    }
                })??;

                if should_add_view && let Some(view) = update_active_view.view {
                    Self::add_view_from_leader(this.clone(), leader_id, &view, cx).await?
                }
            }
            proto::update_followers::Variant::UpdateView(update_view) => {
                let variant = update_view.variant.context("missing update view variant")?;
                let id = update_view.id.context("missing update view id")?;
                let mut tasks = Vec::new();
                this.update_in(cx, |this, window, cx| {
                    let project = this.project.clone();
                    if let Some(state) = this.follower_states.get(&leader_id.into()) {
                        let view_id = ViewId::from_proto(id)?;
                        if let Some(item) = state.items_by_leader_view_id.get(&view_id) {
                            tasks.push(item.view.apply_update_proto(
                                &project,
                                variant.clone(),
                                window,
                                cx,
                            ));
                        }
                    }
                    anyhow::Ok(())
                })??;
                try_join_all(tasks).await.log_err();
            }
        }
        this.update_in(cx, |this, window, cx| {
            this.leader_updated(leader_id, window, cx)
        })?;
        Ok(())
    }

    async fn add_view_from_leader(
        this: WeakEntity<Self>,
        leader_id: PeerId,
        view: &proto::View,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        let this = this.upgrade().context("workspace dropped")?;

        let Some(id) = view.id else {
            anyhow::bail!("no id for view");
        };
        let id = ViewId::from_proto(id)?;
        let panel_id = view
            .panel_id
            .and_then(|value| proto::PanelId::try_from(value).ok());

        let pane = this.update(cx, |this, _cx| {
            let state = this
                .follower_states
                .get(&leader_id.into())
                .context("stopped following")?;
            anyhow::Ok(state.pane().clone())
        })?;
        let existing_item = pane.update_in(cx, |pane, window, cx| {
            let client = this.read(cx).client().clone();
            pane.items().find_map(|item| {
                let item = item.to_followable_item_handle(cx)?;
                if item.remote_id(&client, window, cx) == Some(id) {
                    Some(item)
                } else {
                    None
                }
            })
        })?;
        let item = if let Some(existing_item) = existing_item {
            existing_item
        } else {
            let variant = view.variant.clone();
            anyhow::ensure!(variant.is_some(), "missing view variant");

            let task = cx.update(|window, cx| {
                FollowableViewRegistry::from_state_proto(this.clone(), id, variant, window, cx)
            })?;

            let Some(task) = task else {
                anyhow::bail!(
                    "failed to construct view from leader (maybe from a different version of zed?)"
                );
            };

            let mut new_item = task.await?;
            pane.update_in(cx, |pane, window, cx| {
                let mut item_to_remove = None;
                for (ix, item) in pane.items().enumerate() {
                    if let Some(item) = item.to_followable_item_handle(cx) {
                        match new_item.dedup(item.as_ref(), window, cx) {
                            Some(item::Dedup::KeepExisting) => {
                                new_item =
                                    item.boxed_clone().to_followable_item_handle(cx).unwrap();
                                break;
                            }
                            Some(item::Dedup::ReplaceExisting) => {
                                item_to_remove = Some((ix, item.item_id()));
                                break;
                            }
                            None => {}
                        }
                    }
                }

                if let Some((ix, id)) = item_to_remove {
                    pane.remove_item(id, false, false, window, cx);
                    pane.add_item(new_item.boxed_clone(), false, false, Some(ix), window, cx);
                }
            })?;

            new_item
        };

        this.update_in(cx, |this, window, cx| {
            let state = this.follower_states.get_mut(&leader_id.into())?;
            item.set_leader_id(Some(leader_id.into()), window, cx);
            state.items_by_leader_view_id.insert(
                id,
                FollowerView {
                    view: item,
                    location: panel_id,
                },
            );

            Some(())
        })
        .context("no follower state")?;

        Ok(())
    }

    fn handle_agent_location_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(follower_state) = self.follower_states.get_mut(&CollaboratorId::Agent) else {
            return;
        };

        if let Some(agent_location) = self.project.read(cx).agent_location() {
            let buffer_entity_id = agent_location.buffer.entity_id();
            let view_id = ViewId {
                creator: CollaboratorId::Agent,
                id: buffer_entity_id.as_u64(),
            };
            follower_state.active_view_id = Some(view_id);

            let item = match follower_state.items_by_leader_view_id.entry(view_id) {
                hash_map::Entry::Occupied(entry) => Some(entry.into_mut()),
                hash_map::Entry::Vacant(entry) => {
                    let existing_view =
                        follower_state
                            .center_pane
                            .read(cx)
                            .items()
                            .find_map(|item| {
                                let item = item.to_followable_item_handle(cx)?;
                                if item.buffer_kind(cx) == ItemBufferKind::Singleton
                                    && item.project_item_model_ids(cx).as_slice()
                                        == [buffer_entity_id]
                                {
                                    Some(item)
                                } else {
                                    None
                                }
                            });
                    let view = existing_view.or_else(|| {
                        agent_location.buffer.upgrade().and_then(|buffer| {
                            cx.update_default_global(|registry: &mut ProjectItemRegistry, cx| {
                                registry.build_item(buffer, self.project.clone(), None, window, cx)
                            })?
                            .to_followable_item_handle(cx)
                        })
                    });

                    view.map(|view| {
                        entry.insert(FollowerView {
                            view,
                            location: None,
                        })
                    })
                }
            };

            if let Some(item) = item {
                item.view
                    .set_leader_id(Some(CollaboratorId::Agent), window, cx);
                item.view
                    .update_agent_location(agent_location.position, window, cx);
            }
        } else {
            follower_state.active_view_id = None;
        }

        self.leader_updated(CollaboratorId::Agent, window, cx);
    }

    pub fn update_active_view_for_followers(&mut self, window: &mut Window, cx: &mut App) {
        let mut is_project_item = true;
        let mut update = proto::UpdateActiveView::default();
        if window.is_window_active() {
            let (active_item, panel_id) = self.active_item_for_followers(window, cx);

            if let Some(item) = active_item
                && item.item_focus_handle(cx).contains_focused(window, cx)
            {
                let leader_id = self
                    .pane_for(&*item)
                    .and_then(|pane| self.leader_for_pane(&pane));
                let leader_peer_id = match leader_id {
                    Some(CollaboratorId::PeerId(peer_id)) => Some(peer_id),
                    Some(CollaboratorId::Agent) | None => None,
                };

                if let Some(item) = item.to_followable_item_handle(cx) {
                    let id = item
                        .remote_id(&self.app_state.client, window, cx)
                        .map(|id| id.to_proto());

                    if let Some(id) = id
                        && let Some(variant) = item.to_state_proto(window, cx)
                    {
                        let view = Some(proto::View {
                            id,
                            leader_id: leader_peer_id,
                            variant: Some(variant),
                            panel_id: panel_id.map(|id| id as i32),
                        });

                        is_project_item = item.is_project_item(window, cx);
                        update = proto::UpdateActiveView { view };
                    };
                }
            }
        }

        let active_view_id = update.view.as_ref().and_then(|view| view.id.as_ref());
        if active_view_id != self.last_active_view_id.as_ref() {
            self.last_active_view_id = active_view_id.cloned();
            self.update_followers(
                is_project_item,
                proto::update_followers::Variant::UpdateActiveView(update),
                window,
                cx,
            );
        }
    }

    fn active_item_for_followers(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> (Option<Box<dyn ItemHandle>>, Option<proto::PanelId>) {
        let mut active_item = None;
        let mut panel_id = None;
        for dock in self.all_docks() {
            if dock.focus_handle(cx).contains_focused(window, cx)
                && let Some(panel) = dock.read(cx).active_panel()
                && let Some(pane) = panel.pane(cx)
                && let Some(item) = pane.read(cx).active_item()
            {
                active_item = Some(item);
                panel_id = panel.remote_id();
                break;
            }
        }

        if active_item.is_none() {
            active_item = self.active_pane().read(cx).active_item();
        }
        (active_item, panel_id)
    }

    fn update_followers(
        &self,
        project_only: bool,
        update: proto::update_followers::Variant,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<()> {
        // If this update only applies to for followers in the current project,
        // then skip it unless this project is shared. If it applies to all
        // followers, regardless of project, then set `project_id` to none,
        // indicating that it goes to all followers.
        let project_id = if project_only {
            Some(self.project.read(cx).remote_id()?)
        } else {
            None
        };
        self.app_state().workspace_store.update(cx, |store, cx| {
            store.update_followers(project_id, update, cx)
        })
    }

    pub fn leader_for_pane(&self, pane: &Entity<Pane>) -> Option<CollaboratorId> {
        self.follower_states.iter().find_map(|(leader_id, state)| {
            if state.center_pane == *pane || state.dock_pane.as_ref() == Some(pane) {
                Some(*leader_id)
            } else {
                None
            }
        })
    }

    fn leader_updated(
        &mut self,
        leader_id: impl Into<CollaboratorId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Box<dyn ItemHandle>> {
        cx.notify();

        let leader_id = leader_id.into();
        let (panel_id, item) = match leader_id {
            CollaboratorId::PeerId(peer_id) => self.active_item_for_peer(peer_id, window, cx)?,
            CollaboratorId::Agent => (None, self.active_item_for_agent()?),
        };

        let state = self.follower_states.get(&leader_id)?;
        let mut transfer_focus = state.center_pane.read(cx).has_focus(window, cx);
        let pane;
        if let Some(panel_id) = panel_id {
            pane = self
                .activate_panel_for_proto_id(panel_id, window, cx)?
                .pane(cx)?;
            let state = self.follower_states.get_mut(&leader_id)?;
            state.dock_pane = Some(pane.clone());
        } else {
            pane = state.center_pane.clone();
            let state = self.follower_states.get_mut(&leader_id)?;
            if let Some(dock_pane) = state.dock_pane.take() {
                transfer_focus |= dock_pane.focus_handle(cx).contains_focused(window, cx);
            }
        }

        pane.update(cx, |pane, cx| {
            let focus_active_item = pane.has_focus(window, cx) || transfer_focus;
            if let Some(index) = pane.index_for_item(item.as_ref()) {
                pane.activate_item(index, false, false, window, cx);
            } else {
                pane.add_item(item.boxed_clone(), false, false, None, window, cx)
            }

            if focus_active_item {
                pane.focus_active_item(window, cx)
            }
        });

        Some(item)
    }

    fn active_item_for_agent(&self) -> Option<Box<dyn ItemHandle>> {
        let state = self.follower_states.get(&CollaboratorId::Agent)?;
        let active_view_id = state.active_view_id?;
        Some(
            state
                .items_by_leader_view_id
                .get(&active_view_id)?
                .view
                .boxed_clone(),
        )
    }

    fn active_item_for_peer(
        &self,
        peer_id: PeerId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(Option<PanelId>, Box<dyn ItemHandle>)> {
        let call = self.active_call()?;
        let participant = call.remote_participant_for_peer_id(peer_id, cx)?;
        let leader_in_this_app;
        let leader_in_this_project;
        match participant.location {
            ParticipantLocation::SharedProject { project_id } => {
                leader_in_this_app = true;
                leader_in_this_project = Some(project_id) == self.project.read(cx).remote_id();
            }
            ParticipantLocation::UnsharedProject => {
                leader_in_this_app = true;
                leader_in_this_project = false;
            }
            ParticipantLocation::External => {
                leader_in_this_app = false;
                leader_in_this_project = false;
            }
        };
        let state = self.follower_states.get(&peer_id.into())?;
        let mut item_to_activate = None;
        if let (Some(active_view_id), true) = (state.active_view_id, leader_in_this_app) {
            if let Some(item) = state.items_by_leader_view_id.get(&active_view_id)
                && (leader_in_this_project || !item.view.is_project_item(window, cx))
            {
                item_to_activate = Some((item.location, item.view.boxed_clone()));
            }
        } else if let Some(shared_screen) =
            self.shared_screen_for_peer(peer_id, &state.center_pane, window, cx)
        {
            item_to_activate = Some((None, Box::new(shared_screen)));
        }
        item_to_activate
    }

    fn shared_screen_for_peer(
        &self,
        peer_id: PeerId,
        pane: &Entity<Pane>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<SharedScreen>> {
        self.active_call()?
            .create_shared_screen(peer_id, pane, window, cx)
    }

    pub fn on_window_activation_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.is_window_active() {
            if let Some(database_id) = self.database_id {
                let db = WorkspaceDb::global(cx);
                cx.background_spawn(async move { db.update_timestamp(database_id).await })
                    .detach();
            }
        } else {
            // When window is deactivated, flush any deferred saves since focus has left the window
            self.flush_deferred_saves(window, cx);
            for pane in &self.panes {
                pane.update(cx, |pane, cx| {
                    if let Some(item) = pane.active_item() {
                        item.workspace_deactivated(window, cx);
                    }
                    for item in pane.items() {
                        if matches!(
                            item.workspace_settings(cx).autosave,
                            AutosaveSetting::OnWindowChange | AutosaveSetting::OnFocusChange
                        ) {
                            Pane::autosave_item(item.as_ref(), self.project.clone(), window, cx)
                                .detach_and_log_err(cx);
                        }
                    }
                });
            }
        }
    }

    pub fn active_call(&self) -> Option<&dyn AnyActiveCall> {
        self.active_call.as_ref().map(|(call, _)| &*call.0)
    }

    pub fn active_global_call(&self) -> Option<GlobalAnyActiveCall> {
        self.active_call.as_ref().map(|(call, _)| call.clone())
    }

    fn on_active_call_event(
        &mut self,
        event: &ActiveCallEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ActiveCallEvent::ParticipantLocationChanged { participant_id } => {
                self.leader_updated(participant_id, window, cx);
            }
            ActiveCallEvent::RemoteVideoTracksChanged { participant_id } => {
                self.leader_updated(participant_id, window, cx);
                self.handle_auto_watch_video_tracks_changed(*participant_id, window, cx);
            }
            ActiveCallEvent::LocalScreenShareStarted => {
                if let AutoWatch::Active { .. } = self.auto_watch {
                    self.auto_watch = AutoWatch::Paused;
                    cx.notify();
                }
            }
            ActiveCallEvent::LocalScreenShareStopped => {
                self.handle_auto_watch_local_share_stopped(window, cx);
            }
            ActiveCallEvent::RoomLeft => {
                if self.auto_watch.enabled() {
                    self.auto_watch = AutoWatch::Off;
                    cx.notify();
                }
            }
        }
    }

    pub fn database_id(&self) -> Option<WorkspaceId> {
        self.database_id
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_database_id(&mut self, id: WorkspaceId) {
        self.database_id = Some(id);
    }

    pub fn session_id(&self) -> Option<String> {
        self.session_id.clone()
    }

    fn save_window_bounds(&self, window: &mut Window, cx: &mut App) -> Task<()> {
        let Some(display) = window.display(cx) else {
            return Task::ready(());
        };
        let Ok(display_uuid) = display.uuid() else {
            return Task::ready(());
        };

        let window_bounds = window.inner_window_bounds();
        let database_id = self.database_id;
        let has_paths = !self.root_paths(cx).is_empty();
        let db = WorkspaceDb::global(cx);
        let kvp = db::kvp::KeyValueStore::global(cx);
        let native_window_state = if database_id.is_some() {
            window.native_window_state()
        } else {
            None
        };

        cx.background_executor().spawn(async move {
            if !has_paths {
                persistence::write_default_window_bounds(&kvp, window_bounds, display_uuid)
                    .await
                    .log_err();
            }
            if let Some(database_id) = database_id {
                db.set_window_open_status(
                    database_id,
                    SerializedWindowBounds(window_bounds),
                    display_uuid,
                    native_window_state,
                )
                .await
                .log_err();
            } else {
                persistence::write_default_window_bounds(&kvp, window_bounds, display_uuid)
                    .await
                    .log_err();
            }
        })
    }

    /// Bypass the serialization throttles and write workspace and item state
    /// to the DB immediately. Returns a task the caller can await to ensure the
    /// writes complete before the process exits.
    pub fn flush_serialization(&mut self, window: &mut Window, cx: &mut App) -> Task<()> {
        self._schedule_serialize_workspace.take();
        self._serialize_workspace_task.take();
        self.bounds_save_task_queued.take();

        let serializable_items = self
            .panes
            .iter()
            .flat_map(|pane| pane.read(cx).items())
            .filter_map(|item| item.to_serializable_item_handle(cx))
            .fold(HashMap::default(), |mut items, item| {
                items.entry(item.item_id()).or_insert(item);
                items
            });
        let item_tasks = serializable_items
            .into_values()
            .filter_map(|item| {
                let item_id = item.item_id();
                let task = item.serialize(self, false, cx)?;
                Some(async move {
                    task.await
                        .with_context(|| format!("flushing serialization of item {item_id:?}"))
                })
            })
            .collect::<Vec<_>>();
        let bounds_task = self.save_window_bounds(window, cx);
        let serialize_task = self.serialize_workspace_internal(window, cx);
        cx.background_spawn(async move {
            bounds_task.await;
            serialize_task.await;
            for result in futures::future::join_all(item_tasks).await {
                result.log_err();
            }
        })
    }

    pub fn root_paths(&self, cx: &App) -> Vec<Arc<Path>> {
        let project = self.project().read(cx);
        project
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path())
            .collect::<Vec<_>>()
    }

    #[cfg(target_os = "windows")]
    fn notify_wsl_path(&mut self, wsl_path: util::paths::WslPath, cx: &mut Context<Self>) {
        struct OpenInWsl;
        let util::paths::WslPath { distro, path } = wsl_path;
        self.show_notification(NotificationId::unique::<OpenInWsl>(), cx, move |cx| {
            let display_path = util::markdown::MarkdownInlineCode(&path.to_string_lossy());
            let msg = format!("{display_path} is inside a WSL filesystem, some features may not work unless you open it with WSL remote");
            cx.new(move |cx| {
                MessageNotification::new(msg, cx)
                    .primary_message("Open in WSL")
                    .primary_icon(IconName::FolderOpen)
                    .primary_on_click(move |window, cx| {
                        window.dispatch_action(Box::new(remote::OpenWslPath {
                            distro: remote::WslConnectionOptions {
                                distro_name: distro.clone(),
                                user: None,
                            },
                            paths: vec![path.clone().into()],
                        }), cx)
                    })
            })
        });
    }

    fn remove_panes(&mut self, member: Member, window: &mut Window, cx: &mut Context<Workspace>) {
        match member {
            Member::Axis(PaneAxis { members, .. }) => {
                for child in members.iter() {
                    self.remove_panes(child.clone(), window, cx)
                }
            }
            Member::Pane(pane) => {
                self.force_remove_pane(&pane, &None, window, cx);
            }
        }
    }

    fn remove_from_session(&mut self, window: &mut Window, cx: &mut App) -> Task<()> {
        self.session_id.take();
        self.serialize_workspace_internal(window, cx)
    }

    fn force_remove_pane(
        &mut self,
        pane: &Entity<Pane>,
        focus_on: &Option<Entity<Pane>>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let removing_active_pane = self.active_pane() == pane;
        self.panes.retain(|p| p != pane);
        if let Some(focus_on) = focus_on {
            if removing_active_pane {
                self.set_active_pane(focus_on, window, cx);
            }
            focus_on.update(cx, |pane, cx| window.focus(&pane.focus_handle(cx), cx));
        } else if removing_active_pane {
            let fallback_pane = self.panes.last().unwrap().clone();
            self.set_active_pane(&fallback_pane, window, cx);
            if !self.has_active_modal(window, cx) {
                fallback_pane.update(cx, |pane, cx| window.focus(&pane.focus_handle(cx), cx));
            }
        }
        if self.last_active_center_pane == Some(pane.downgrade()) {
            self.last_active_center_pane = None;
        }
        cx.notify();
    }

    fn serialize_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self._schedule_serialize_workspace.is_none() {
            self._schedule_serialize_workspace =
                Some(cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(SERIALIZATION_THROTTLE_TIME)
                        .await;
                    this.update_in(cx, |this, window, cx| {
                        this._serialize_workspace_task =
                            Some(this.serialize_workspace_internal(window, cx));
                        this._schedule_serialize_workspace.take();
                    })
                    .log_err();
                }));
        }
    }

    fn serialize_workspace_internal(&self, window: &mut Window, cx: &mut App) -> Task<()> {
        let Some(database_id) = self.database_id() else {
            return Task::ready(());
        };
        fn build_serialized_pane_group(
            pane_group: &Member,
            window: &mut Window,
            cx: &mut App,
        ) -> SerializedPaneGroup {
            match pane_group {
                Member::Axis(PaneAxis {
                    axis,
                    members,
                    flexes,
                    bounding_boxes: _,
                }) => SerializedPaneGroup::Group {
                    axis: SerializedAxis(*axis),
                    children: members
                        .iter()
                        .map(|member| build_serialized_pane_group(member, window, cx))
                        .collect::<Vec<_>>(),
                    flexes: Some(PaneAxis::flexes_with_collapsed_shown(
                        members,
                        &flexes.lock(),
                        cx,
                    )),
                },
                Member::Pane(pane_handle) => {
                    SerializedPaneGroup::Pane(serialize_pane_handle(pane_handle, window, cx))
                }
            }
        }

        fn build_serialized_docks(
            this: &Workspace,
            window: &mut Window,
            cx: &mut App,
        ) -> DockStructure {
            this.capture_dock_state(window, cx)
        }

        match self.workspace_location(cx) {
            WorkspaceLocation::Location(location, paths) => {
                let mut bookmarks = self.project.update(cx, |project, cx| {
                    project
                        .bookmark_store()
                        .read(cx)
                        .all_serialized_bookmarks(cx)
                });

                let mut breakpoints = self.project.update(cx, |project, cx| {
                    project
                        .breakpoint_store()
                        .read(cx)
                        .all_source_breakpoints(cx)
                });
                let user_toolchains = self
                    .project
                    .read(cx)
                    .user_toolchains(cx)
                    .unwrap_or_default();

                let mut center_group = build_serialized_pane_group(&self.center.root, window, cx);
                let mut docks = build_serialized_docks(self, window, cx);
                if let Some(restoring_from) = self.restoring_from.borrow().clone() {
                    if self.restoring_workspace.get() {
                        center_group = restoring_from
                            .center_group
                            .with_panes_opened_while_restoring(center_group);
                        docks = restoring_from.docks;
                        add_saved_rows(&mut bookmarks, restoring_from.bookmarks, |bookmark| {
                            bookmark.row
                        });
                    }
                    add_saved_rows(&mut breakpoints, restoring_from.breakpoints, |breakpoint| {
                        breakpoint.row
                    });
                }
                let default_docks = (paths.is_empty()
                    && location == SerializedWorkspaceLocation::Local)
                    .then(|| docks.clone());
                let window_bounds = Some(SerializedWindowBounds(window.window_bounds()));
                let identity_paths_hint = self.project_group_key(cx).path_list().clone();
                let recent_navigation_history = self.persisted_recent_navigation_history.clone();
                let path_style = self.path_style(cx);

                let serialized_workspace = SerializedWorkspace {
                    id: database_id,
                    location,
                    paths,
                    identity_paths: Some(identity_paths_hint),
                    center_group,
                    window_bounds,
                    display: Default::default(),
                    docks,
                    centered_layout: self.centered_layout,
                    session_id: self.session_id.clone(),
                    bookmarks,
                    breakpoints,
                    window_id: Some(window.window_handle().window_id().as_u64()),
                    user_toolchains,
                    recent_navigation_history,
                    path_style,
                };

                let lazy_panels = self.open_lazy_panels(cx);
                let db = WorkspaceDb::global(cx);
                let kvp = db::kvp::KeyValueStore::global(cx);
                cx.background_spawn(async move {
                    if let Some(lazy_panels) = lazy_panels {
                        kvp.write_kvp(lazy_panels_key(database_id), lazy_panels)
                            .await
                            .log_err();
                    }
                    if let Some(docks) = default_docks {
                        persistence::write_default_dock_state(&kvp, docks)
                            .await
                            .log_err();
                    }
                    db.save_workspace(serialized_workspace).await;
                })
            }
            WorkspaceLocation::None => {
                // Save dock state for empty non-local workspaces
                let docks = build_serialized_docks(self, window, cx);
                let kvp = db::kvp::KeyValueStore::global(cx);
                cx.background_spawn(async move {
                    persistence::write_default_dock_state(&kvp, docks)
                        .await
                        .log_err();
                })
            }
        }
    }

    /// The panels added on demand that should come back after a restart, as JSON. Closing a
    /// panel only hides its dock, so the one a closed dock was showing is the one the user
    /// closed and is left out.
    fn open_lazy_panels(&self, cx: &App) -> Option<String> {
        let registry = cx.try_global::<LazyPanels>()?;
        let mut names: Vec<&str> = Vec::new();
        for dock in self.all_docks() {
            let dock = dock.read(cx);
            let closed_panel = (!dock.is_open())
                .then(|| dock.active_panel().map(|panel| panel.persistent_name()))
                .flatten();
            names.extend(
                dock.panel_persistent_names()
                    .into_iter()
                    .filter(|name| registry.0.contains_key(name) && Some(*name) != closed_panel),
            );
        }
        serde_json::to_string(&names).log_err()
    }

    /// Adds back the panels created on demand that were open when the workspace was saved, so
    /// the docks can make them active again.
    fn restore_lazy_panels(
        &mut self,
        workspace_id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(registry) = cx.try_global::<LazyPanels>() else {
            return;
        };
        let saved = db::kvp::KeyValueStore::global(cx)
            .read_kvp(&lazy_panels_key(workspace_id))
            .log_err()
            .flatten();
        let Some(names) =
            saved.and_then(|saved| serde_json::from_str::<Vec<String>>(&saved).log_err())
        else {
            return;
        };
        let restorers: Vec<PanelRestorer> = names
            .iter()
            .filter_map(|name| registry.0.get(name.as_str()).copied())
            .collect();
        for restore in restorers {
            restore(self, window, cx);
        }
    }

    fn workspace_location(&self, cx: &App) -> WorkspaceLocation {
        let paths = PathList::new(&self.root_paths(cx));
        if let Some(connection) = self.project.read(cx).remote_connection_options(cx).cloned() {
            WorkspaceLocation::Location(SerializedWorkspaceLocation::Remote(connection), paths)
        } else if self.project.read(cx).is_local() {
            WorkspaceLocation::Location(SerializedWorkspaceLocation::Local, paths)
        } else {
            WorkspaceLocation::None
        }
    }

    fn update_history(&self, cx: &mut App) {
        let Some(id) = self.database_id() else {
            return;
        };
        if !self.project.read(cx).is_local() {
            return;
        }
        if let Some(manager) = HistoryManager::global(cx) {
            let paths = PathList::new(&self.root_paths(cx));
            manager.update(cx, |this, cx| {
                this.update_history(id, HistoryManagerEntry::new(id, &paths), cx);
            });
        }
    }

    async fn serialize_items(
        this: &WeakEntity<Self>,
        items_rx: UnboundedReceiver<Box<dyn SerializableItemHandle>>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        const CHUNK_SIZE: usize = 200;

        let mut serializable_items = items_rx.ready_chunks(CHUNK_SIZE);

        while let Some(items_received) = serializable_items.next().await {
            let unique_items =
                items_received
                    .into_iter()
                    .fold(HashMap::default(), |mut acc, item| {
                        acc.entry(item.item_id()).or_insert(item);
                        acc
                    });

            // We use into_iter() here so that the references to the items are moved into
            // the tasks and not kept alive while we're sleeping.
            for (_, item) in unique_items.into_iter() {
                if let Ok(Some(task)) =
                    this.update(cx, |workspace, cx| item.serialize(workspace, false, cx))
                {
                    cx.background_spawn(async move { task.await.log_err() })
                        .detach();
                }
            }

            cx.background_executor()
                .timer(SERIALIZATION_THROTTLE_TIME)
                .await;
        }

        Ok(())
    }

    pub(crate) fn enqueue_item_serialization(
        &mut self,
        item: Box<dyn SerializableItemHandle>,
    ) -> Result<()> {
        self.serializable_items_tx
            .unbounded_send(item)
            .map_err(|err| anyhow!("failed to send serializable item over channel: {err}"))
    }

    pub(crate) fn load_workspace(
        serialized_workspace: SerializedWorkspace,
        paths_to_open: Vec<Option<ProjectPath>>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Task<Result<Vec<Option<Box<dyn ItemHandle>>>>> {
        cx.spawn_in(window, async move |workspace, cx| {
            let recent_navigation_history = serialized_workspace.recent_navigation_history.clone();
            let workspace_id = serialized_workspace.id;
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.persisted_recent_navigation_history = recent_navigation_history;
                workspace.restoring_workspace.set(true);
                // Before the pane tree: restored panel tabs are only kept in a scene.
                workspace.restore_active_scene(workspace_id, window, cx);
                workspace.restore_mode(workspace_id, window, cx);
            })?;
            let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;

            let mut center_group = None;
            let mut center_items = None;

            // Traverse the splits tree and add to things
            if let Some((group, active_pane, items)) = serialized_workspace
                .center_group
                .deserialize(&project, serialized_workspace.id, workspace.clone(), cx)
                .await
            {
                center_items = Some(items);
                center_group = Some((group, active_pane))
            }

            let mut items_by_project_path = HashMap::default();
            let mut item_ids_by_kind = HashMap::default();
            let mut all_deserialized_items = Vec::default();
            cx.update(|_, cx| {
                for item in center_items.unwrap_or_default().into_iter().flatten() {
                    if let Some(serializable_item_handle) = item.to_serializable_item_handle(cx) {
                        item_ids_by_kind
                            .entry(serializable_item_handle.serialized_item_kind())
                            .or_insert(Vec::new())
                            .push(item.item_id().as_u64() as ItemId);
                    }

                    if let Some(project_path) = item.project_path(cx) {
                        items_by_project_path.insert(project_path, item.clone());
                    }
                    all_deserialized_items.push(item);
                }
            })?;

            let opened_items = paths_to_open
                .into_iter()
                .map(|path_to_open| {
                    path_to_open
                        .and_then(|path_to_open| items_by_project_path.remove(&path_to_open))
                })
                .collect::<Vec<_>>();

            // Remove old panes from workspace panes list
            workspace.update_in(cx, |workspace, window, cx| {
                if let Some((center_group, active_pane)) = center_group {
                    let item_in_use = workspace.active_item(cx);
                    let panes_used_while_restoring = if workspace.restoring_from.borrow().is_some()
                    {
                        workspace
                            .center
                            .panes()
                            .into_iter()
                            .cloned()
                            .collect::<Vec<_>>()
                    } else {
                        Vec::new()
                    };
                    let mut items_opened_while_restoring = Vec::new();
                    for pane in panes_used_while_restoring {
                        let items = pane
                            .read(cx)
                            .items()
                            .map(|item| item.boxed_clone())
                            .collect::<Vec<_>>();
                        pane.update(cx, |pane, cx| {
                            for item in &items {
                                pane.remove_item(item.item_id(), false, false, window, cx);
                            }
                        });
                        items_opened_while_restoring.extend(items);
                    }
                    workspace.remove_panes(workspace.center.root.clone(), window, cx);

                    // Swap workspace center group
                    workspace.center = PaneGroup::with_root(center_group);

                    workspace.mark_panel_panes(cx);

                    if let Some(active_pane) = active_pane {
                        workspace.set_active_pane(&active_pane, window, cx);
                        cx.focus_self(window);
                    } else {
                        workspace.set_active_pane(&workspace.center.first_pane(), window, cx);
                    }

                    let restored_pane = workspace.active_pane.clone();
                    let mut kept_item_in_use = None;
                    for item in items_opened_while_restoring {
                        let was_in_use = item_in_use
                            .as_ref()
                            .is_some_and(|item_in_use| item_in_use.item_id() == item.item_id());
                        let restored_item = item.project_path(cx).and_then(|project_path| {
                            workspace.panes.iter().find_map(|pane| {
                                pane.read(cx).item_for_path(project_path.clone(), cx)
                            })
                        });
                        let kept_item = match restored_item {
                            Some(restored_item) => restored_item,
                            None => {
                                if let Some(serializable_item) =
                                    item.to_serializable_item_handle(cx)
                                    && let Some(item_ids) = item_ids_by_kind
                                        .get_mut(&serializable_item.serialized_item_kind())
                                {
                                    item_ids.push(item.item_id().as_u64() as ItemId);
                                }
                                restored_pane.update(cx, |pane, cx| {
                                    let end = pane.items_len();
                                    pane.add_item_inner(
                                        item.boxed_clone(),
                                        false,
                                        false,
                                        false,
                                        Some(end),
                                        window,
                                        cx,
                                    );
                                });
                                item
                            }
                        };
                        if was_in_use {
                            kept_item_in_use = Some(kept_item);
                        }
                    }
                    if let Some(item) = kept_item_in_use {
                        workspace.activate_item(item.as_ref(), true, true, window, cx);
                    }
                }

                workspace.restore_lazy_panels(serialized_workspace.id, window, cx);
                let docks = serialized_workspace.docks;

                for (dock, serialized_dock) in [
                    (&mut workspace.right_dock, docks.right),
                    (&mut workspace.left_dock, docks.left),
                    (&mut workspace.bottom_dock, docks.bottom),
                ]
                .iter_mut()
                {
                    dock.update(cx, |dock, cx| {
                        dock.restore_serialized_state(serialized_dock.clone(), window, cx);
                    });
                }
                workspace.finish_scene_restoration(window, cx);

                workspace.restoring_workspace.set(false);
                cx.notify();
            })?;

            project
                .update(cx, |project, cx| {
                    project.bookmark_store().update(cx, |bookmark_store, cx| {
                        bookmark_store.load_serialized_bookmarks(serialized_workspace.bookmarks, cx)
                    })
                })
                .await
                .log_err();

            let _ = project
                .update(cx, |project, cx| {
                    project
                        .breakpoint_store()
                        .update(cx, |breakpoint_store, cx| {
                            breakpoint_store
                                .with_serialized_breakpoints(serialized_workspace.breakpoints, cx)
                        })
                })
                .await;
            workspace.update(cx, |workspace, _| {
                workspace.restoring_from.borrow_mut().take();
            })?;

            // Clean up all the items that have _not_ been loaded. Our ItemIds aren't stable. That means
            // after loading the items, we might have different items and in order to avoid
            // the database filling up, we delete items that haven't been loaded now.
            //
            // The items that have been loaded, have been saved after they've been added to the workspace.
            let clean_up_tasks = workspace.update_in(cx, |_, window, cx| {
                item_ids_by_kind
                    .into_iter()
                    .map(|(item_kind, loaded_items)| {
                        SerializableItemRegistry::cleanup(
                            item_kind,
                            serialized_workspace.id,
                            loaded_items,
                            window,
                            cx,
                        )
                        .log_err()
                    })
                    .collect::<Vec<_>>()
            })?;

            futures::future::join_all(clean_up_tasks).await;

            workspace
                .update_in(cx, |workspace, window, cx| {
                    // Serialize ourself to make sure our timestamps and any pane / item changes are replicated
                    workspace.serialize_workspace_internal(window, cx).detach();

                    // Ensure that we mark the window as edited if we did load dirty items
                    workspace.update_window_edited(window, cx);
                })
                .ok();

            Ok(opened_items)
        })
    }

    pub fn key_context(&self, cx: &App) -> KeyContext {
        let mut context = KeyContext::new_with_defaults(cx.platform_info().os);
        context.add("Workspace");
        context.set("keyboard_layout", cx.keyboard_layout().name().to_string());
        if let Some(status) = self
            .debugger_provider
            .as_ref()
            .and_then(|provider| provider.active_thread_state(cx))
        {
            match status {
                ThreadStatus::Running | ThreadStatus::Stepping => {
                    context.add("debugger_running");
                }
                ThreadStatus::Stopped => context.add("debugger_stopped"),
                ThreadStatus::Exited | ThreadStatus::Ended => {}
            }
            // A coarse "there is a live debug session" flag (running, stepping,
            // or stopped at a breakpoint) used to gate debugger controls like
            // step/pause/stop. Distinct from `debugger_running`, which is only
            // true while the program is actually executing.
            if matches!(
                status,
                ThreadStatus::Running | ThreadStatus::Stepping | ThreadStatus::Stopped
            ) {
                context.add("debugger_session");
            }
        }

        if self.left_dock.read(cx).is_open() {
            if let Some(active_panel) = self.left_dock.read(cx).active_panel() {
                context.set("left_dock", active_panel.panel_key());
            }
        }

        if self.right_dock.read(cx).is_open() {
            if let Some(active_panel) = self.right_dock.read(cx).active_panel() {
                context.set("right_dock", active_panel.panel_key());
            }
        }

        if self.bottom_dock.read(cx).is_open() {
            if let Some(active_panel) = self.bottom_dock.read(cx).active_panel() {
                context.set("bottom_dock", active_panel.panel_key());
            }
        }

        context
    }

    /// Multiworkspace uses this to add workspace action handling to itself
    pub fn actions(&self, div: Div, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let active_item_is_read_only = self
            .active_item(cx)
            .is_some_and(|item| !item.capability(cx).editable());

        let div = scene::add_scene_action_listeners(div, cx);
        self.add_workspace_actions_listeners(div, window, cx)
            .on_action(cx.listener(
                |_workspace, action_sequence: &settings::ActionSequence, window, cx| {
                    for action in &action_sequence.0 {
                        window.dispatch_action(action.boxed_clone(), cx);
                    }
                },
            ))
            .on_action(cx.listener(Self::close_inactive_items_and_panes))
            .on_action(cx.listener(Self::close_all_items_and_panes))
            .on_action(cx.listener(Self::close_item_in_all_panes))
            .on_action(cx.listener(Self::save_all))
            .on_action(cx.listener(Self::send_keystrokes))
            .on_action(cx.listener(Self::add_folder_to_project))
            .on_action(cx.listener(Self::follow_next_collaborator))
            .on_action(cx.listener(Self::activate_pane_at_index))
            .on_action(cx.listener(Self::move_item_to_pane_at_index))
            .on_action(cx.listener(Self::move_focused_panel_to_next_position))
            .on_action(cx.listener(Self::reopen_last_picker))
            .on_action(cx.listener(Self::toggle_edit_predictions_all_files))
            .on_action(cx.listener(Self::toggle_theme_mode))
            .on_action(cx.listener(|workspace, _: &Unfollow, window, cx| {
                let pane = workspace.active_pane().clone();
                workspace.unfollow_in_pane(&pane, window, cx);
            }))
            .when(!active_item_is_read_only, |this| {
                this.on_action(cx.listener(|workspace, action: &Save, window, cx| {
                    workspace
                        .save_active_item(
                            action.save_intent.unwrap_or(SaveIntent::Save),
                            window,
                            cx,
                        )
                        .detach_and_prompt_err("Failed to save", window, cx, |_, _, _| None);
                }))
                .on_action(cx.listener(|workspace, _: &FormatAndSave, window, cx| {
                    workspace
                        .save_active_item(SaveIntent::FormatAndSave, window, cx)
                        .detach_and_prompt_err("Failed to save", window, cx, |_, _, _| None);
                }))
                .on_action(cx.listener(
                    |workspace, _: &SaveWithoutFormat, window, cx| {
                        workspace
                            .save_active_item(SaveIntent::SaveWithoutFormat, window, cx)
                            .detach_and_prompt_err("Failed to save", window, cx, |_, _, _| None);
                    },
                ))
            })
            .on_action(cx.listener(|workspace, _: &SaveAs, window, cx| {
                workspace
                    .save_active_item(SaveIntent::SaveAs, window, cx)
                    .detach_and_prompt_err("Failed to save", window, cx, |_, _, _| None);
            }))
            .on_action(
                cx.listener(|workspace, _: &ActivatePreviousPane, window, cx| {
                    workspace.activate_previous_pane(window, cx)
                }),
            )
            .on_action(cx.listener(|workspace, _: &ActivateNextPane, window, cx| {
                workspace.activate_next_pane(window, cx)
            }))
            .on_action(cx.listener(|workspace, _: &ActivateLastPane, window, cx| {
                workspace.activate_last_pane(window, cx)
            }))
            .on_action(cx.listener(|workspace, _: &FocusNextPart, window, cx| {
                workspace.move_part_focus(true, window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &FocusPreviousPart, window, cx| {
                workspace.move_part_focus(false, window, cx);
            }))
            .on_action(
                cx.listener(|workspace, _: &ActivateNextWindow, _window, cx| {
                    workspace.activate_next_window(cx)
                }),
            )
            .on_action(
                cx.listener(|workspace, _: &ActivatePreviousWindow, _window, cx| {
                    workspace.activate_previous_window(cx)
                }),
            )
            .on_action(cx.listener(|workspace, _: &ActivatePaneLeft, window, cx| {
                workspace.activate_pane_in_direction(SplitDirection::Left, window, cx)
            }))
            .on_action(cx.listener(|workspace, _: &ActivatePaneRight, window, cx| {
                workspace.activate_pane_in_direction(SplitDirection::Right, window, cx)
            }))
            .on_action(cx.listener(|workspace, _: &ActivatePaneUp, window, cx| {
                workspace.activate_pane_in_direction(SplitDirection::Up, window, cx)
            }))
            .on_action(cx.listener(|workspace, _: &ActivatePaneDown, window, cx| {
                workspace.activate_pane_in_direction(SplitDirection::Down, window, cx)
            }))
            .on_action(cx.listener(
                |workspace, action: &MoveItemToPaneInDirection, window, cx| {
                    workspace.move_item_to_pane_in_direction(action, window, cx)
                },
            ))
            .on_action(cx.listener(|workspace, _: &SwapPaneLeft, _, cx| {
                workspace.swap_pane_in_direction(SplitDirection::Left, cx)
            }))
            .on_action(cx.listener(|workspace, _: &SwapPaneRight, _, cx| {
                workspace.swap_pane_in_direction(SplitDirection::Right, cx)
            }))
            .on_action(cx.listener(|workspace, _: &SwapPaneUp, _, cx| {
                workspace.swap_pane_in_direction(SplitDirection::Up, cx)
            }))
            .on_action(cx.listener(|workspace, _: &SwapPaneDown, _, cx| {
                workspace.swap_pane_in_direction(SplitDirection::Down, cx)
            }))
            .on_action(cx.listener(|workspace, _: &SwapPaneAdjacent, window, cx| {
                const DIRECTION_PRIORITY: [SplitDirection; 4] = [
                    SplitDirection::Down,
                    SplitDirection::Up,
                    SplitDirection::Right,
                    SplitDirection::Left,
                ];
                for dir in DIRECTION_PRIORITY {
                    if workspace.find_pane_in_direction(dir, cx).is_some() {
                        workspace.swap_pane_in_direction(dir, cx);
                        workspace.activate_pane_in_direction(dir.opposite(), window, cx);
                        break;
                    }
                }
            }))
            .on_action(cx.listener(|workspace, _: &MovePaneLeft, _, cx| {
                workspace.move_pane_to_border(SplitDirection::Left, cx)
            }))
            .on_action(cx.listener(|workspace, _: &MovePaneRight, _, cx| {
                workspace.move_pane_to_border(SplitDirection::Right, cx)
            }))
            .on_action(cx.listener(|workspace, _: &MovePaneUp, _, cx| {
                workspace.move_pane_to_border(SplitDirection::Up, cx)
            }))
            .on_action(cx.listener(|workspace, _: &MovePaneDown, _, cx| {
                workspace.move_pane_to_border(SplitDirection::Down, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleLeftDock, window, cx| {
                this.toggle_dock(DockPosition::Left, window, cx);
            }))
            .on_action(cx.listener(
                |workspace: &mut Workspace, _: &ToggleRightDock, window, cx| {
                    workspace.toggle_dock(DockPosition::Right, window, cx);
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, _: &ToggleDevicesDock, window, cx| {
                    workspace.toggle_dock(DockPosition::Devices, window, cx);
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, _: &ToggleBottomDock, window, cx| {
                    workspace.toggle_dock(DockPosition::Bottom, window, cx);
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, _: &CloseActiveDock, window, cx| {
                    if !workspace.close_active_dock(window, cx) {
                        cx.propagate();
                    }
                },
            ))
            .on_action(
                cx.listener(|workspace: &mut Workspace, _: &CloseAllDocks, window, cx| {
                    workspace.close_all_docks(window, cx);
                }),
            )
            .on_action(cx.listener(Self::toggle_all_docks))
            .on_action(cx.listener(
                |workspace: &mut Workspace, _: &ClearAllNotifications, _, cx| {
                    workspace.clear_all_notifications(cx);
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, _: &ClearNavigationHistory, window, cx| {
                    workspace.clear_navigation_history(window, cx);
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, _: &SuppressNotification, _, cx| {
                    if let Some((notification_id, _)) = workspace.notifications.pop() {
                        workspace.suppress_notification(&notification_id, cx);
                    }
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, _: &ToggleWorktreeSecurity, window, cx| {
                    workspace.show_worktree_trust_security_modal(true, window, cx);
                },
            ))
            .on_action(
                cx.listener(|_: &mut Workspace, _: &ClearTrustedWorktrees, _, cx| {
                    if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
                        trusted_worktrees.update(cx, |trusted_worktrees, _| {
                            trusted_worktrees.clear_trusted_paths()
                        });
                        let db = WorkspaceDb::global(cx);
                        cx.spawn(async move |_, cx| {
                            db.clear_restricted_worktrees().await.log_err();
                            if db.clear_trusted_worktrees().await.log_err().is_some() {
                                cx.update(|cx| reload(cx));
                            }
                        })
                        .detach();
                    }
                }),
            )
            .on_action(cx.listener(
                |workspace: &mut Workspace, _: &ReopenClosedItem, window, cx| {
                    workspace.reopen_closed_item(window, cx).detach();
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, _: &ResetActiveDockSize, window, cx| {
                    if let Some(dock) = workspace.active_dock(window, cx).cloned() {
                        dock.update(cx, |dock, cx| {
                            dock.reset_panel_sizes(window, cx);
                        });
                    }
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, _: &ResetOpenDocksSize, window, cx| {
                    for dock in workspace.all_docks() {
                        if dock.read(cx).visible_panel().is_some() {
                            dock.update(cx, |dock, cx| {
                                dock.reset_panel_sizes(window, cx);
                            });
                        }
                    }
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, _: &ResetPaneSizes, _window, cx| {
                    workspace.reset_pane_sizes(cx);
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, act: &IncreaseActiveDockSize, window, cx| {
                    adjust_active_dock_size_by_px(
                        px_with_ui_font_fallback(act.px, cx),
                        workspace,
                        window,
                        cx,
                    );
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, act: &DecreaseActiveDockSize, window, cx| {
                    adjust_active_dock_size_by_px(
                        px_with_ui_font_fallback(act.px, cx) * -1.,
                        workspace,
                        window,
                        cx,
                    );
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, act: &IncreaseOpenDocksSize, window, cx| {
                    adjust_open_docks_size_by_px(
                        px_with_ui_font_fallback(act.px, cx),
                        workspace,
                        window,
                        cx,
                    );
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, act: &DecreaseOpenDocksSize, window, cx| {
                    adjust_open_docks_size_by_px(
                        px_with_ui_font_fallback(act.px, cx) * -1.,
                        workspace,
                        window,
                        cx,
                    );
                },
            ))
            .on_action(cx.listener(Workspace::toggle_centered_layout))
            .on_action(cx.listener(Workspace::show_central))
            .on_action(cx.listener(Workspace::show_code))
            .on_action(cx.listener(Workspace::toggle_mode))
            .on_action(cx.listener(Workspace::toggle_editor_zoom))
            .on_action(cx.listener(
                |workspace: &mut Workspace, action: &pane::ActivateNextItem, window, cx| {
                    if let Some(active_dock) = workspace.active_dock(window, cx) {
                        let dock = active_dock.read(cx);
                        if let Some(active_panel) = dock.active_panel() {
                            if active_panel.pane(cx).is_none() {
                                let mut recent_pane: Option<Entity<Pane>> = None;
                                let mut recent_timestamp = 0;
                                for pane_handle in workspace.panes() {
                                    let pane = pane_handle.read(cx);
                                    for entry in pane.activation_history() {
                                        if entry.timestamp > recent_timestamp {
                                            recent_timestamp = entry.timestamp;
                                            recent_pane = Some(pane_handle.clone());
                                        }
                                    }
                                }

                                if let Some(pane) = recent_pane {
                                    let wrap_around = action.wrap_around;
                                    pane.update(cx, |pane, cx| {
                                        let current_index = pane.active_item_index();
                                        let items_len = pane.items_len();
                                        if items_len > 0 {
                                            let next_index = if current_index + 1 < items_len {
                                                current_index + 1
                                            } else if wrap_around {
                                                0
                                            } else {
                                                return;
                                            };
                                            pane.activate_item(
                                                next_index, false, false, window, cx,
                                            );
                                        }
                                    });
                                    return;
                                }
                            }
                        }
                    }
                    cx.propagate();
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, action: &pane::ActivatePreviousItem, window, cx| {
                    if let Some(active_dock) = workspace.active_dock(window, cx) {
                        let dock = active_dock.read(cx);
                        if let Some(active_panel) = dock.active_panel() {
                            if active_panel.pane(cx).is_none() {
                                let mut recent_pane: Option<Entity<Pane>> = None;
                                let mut recent_timestamp = 0;
                                for pane_handle in workspace.panes() {
                                    let pane = pane_handle.read(cx);
                                    for entry in pane.activation_history() {
                                        if entry.timestamp > recent_timestamp {
                                            recent_timestamp = entry.timestamp;
                                            recent_pane = Some(pane_handle.clone());
                                        }
                                    }
                                }

                                if let Some(pane) = recent_pane {
                                    let wrap_around = action.wrap_around;
                                    pane.update(cx, |pane, cx| {
                                        let current_index = pane.active_item_index();
                                        let items_len = pane.items_len();
                                        if items_len > 0 {
                                            let prev_index = if current_index > 0 {
                                                current_index - 1
                                            } else if wrap_around {
                                                items_len.saturating_sub(1)
                                            } else {
                                                return;
                                            };
                                            pane.activate_item(
                                                prev_index, false, false, window, cx,
                                            );
                                        }
                                    });
                                    return;
                                }
                            }
                        }
                    }
                    cx.propagate();
                },
            ))
            .on_action(cx.listener(
                |workspace: &mut Workspace, action: &pane::CloseActiveItem, window, cx| {
                    if let Some(active_dock) = workspace.active_dock(window, cx) {
                        let dock = active_dock.read(cx);
                        if let Some(active_panel) = dock.active_panel() {
                            if active_panel.pane(cx).is_none() {
                                let active_pane = workspace.active_pane().clone();
                                active_pane.update(cx, |pane, cx| {
                                    pane.close_active_item(action, window, cx)
                                        .detach_and_log_err(cx);
                                });
                                return;
                            }
                        }
                    }
                    cx.propagate();
                },
            ))
            .on_action(
                cx.listener(|workspace, _: &ToggleReadOnlyFile, window, cx| {
                    let pane = workspace.active_pane().clone();
                    if let Some(item) = pane.read(cx).active_item() {
                        item.toggle_read_only(window, cx);
                    }
                }),
            )
            .on_action(cx.listener(|workspace, _: &FocusCenterPane, window, cx| {
                workspace.focus_center_pane(window, cx);
            }))
            .on_action(cx.listener(Workspace::clear_bookmarks))
            .on_action(cx.listener(Workspace::cancel))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_random_database_id(&mut self) {
        self.database_id = Some(WorkspaceId(Uuid::new_v4().as_u64_pair().0 as i64));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_new(project: Entity<Project>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        use node_runtime::NodeRuntime;
        use session::Session;

        let client = project.read(cx).client();
        let user_store = project.read(cx).user_store();
        let workspace_store = cx.new(|cx| WorkspaceStore::new(client.clone(), cx));
        let session = cx.new(|cx| AppSession::new(Session::test(), cx));
        window.activate_window();
        let app_state = Arc::new(AppState {
            languages: project.read(cx).languages().clone(),
            workspace_store,
            client,
            user_store,
            fs: project.read(cx).fs().clone(),
            build_window_options: |_, _| Default::default(),
            node_runtime: NodeRuntime::unavailable(),
            session,
        });
        let workspace = Self::new(Default::default(), project, app_state, window, cx);
        workspace
            .active_pane
            .update(cx, |pane, cx| window.focus(&pane.focus_handle(cx), cx));
        workspace
    }

    pub fn register_action<A: Action>(
        &mut self,
        callback: impl Fn(&mut Self, &A, &mut Window, &mut Context<Self>) + 'static,
    ) -> &mut Self {
        let callback = Arc::new(callback);

        self.workspace_actions.push(Box::new(move |div, _, _, cx| {
            let callback = callback.clone();
            div.on_action(cx.listener(move |workspace, event, window, cx| {
                (callback)(workspace, event, window, cx)
            }))
        }));
        self
    }
    pub fn register_action_renderer(
        &mut self,
        callback: impl Fn(Div, &Workspace, &mut Window, &mut Context<Self>) -> Div + 'static,
    ) -> &mut Self {
        self.workspace_actions.push(Box::new(callback));
        self
    }

    fn add_workspace_actions_listeners(
        &self,
        mut div: Div,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        for action in self.workspace_actions.iter() {
            div = (action)(div, self, window, cx)
        }
        div
    }

    pub fn has_active_modal(&self, _: &mut Window, cx: &mut App) -> bool {
        self.modal_layer.read(cx).has_active_modal()
    }

    pub fn active_modal<V: ManagedView + 'static>(&self, cx: &App) -> Option<Entity<V>> {
        self.modal_layer.read(cx).active_modal()
    }

    /// Toggles a modal of type `V`. If a modal of the same type is currently active,
    /// it will be hidden. If a different modal is active, it will be replaced with the new one.
    /// If no modal is active, the new modal will be shown.
    ///
    /// If closing the current modal fails (e.g., due to `on_before_dismiss` returning
    /// `DismissDecision::Dismiss(false)` or `DismissDecision::Pending`), the new modal
    /// will not be shown.
    pub fn toggle_modal<V: ModalView, B>(&mut self, window: &mut Window, cx: &mut App, build: B)
    where
        B: FnOnce(&mut Window, &mut Context<V>) -> V,
    {
        self.modal_layer.update(cx, |modal_layer, cx| {
            modal_layer.toggle_modal(window, cx, build)
        })
    }

    pub fn hide_modal(&mut self, window: &mut Window, cx: &mut App) -> bool {
        self.modal_layer
            .update(cx, |modal_layer, cx| modal_layer.hide_modal(window, cx))
    }

    fn reopen_last_picker(
        &mut self,
        _: &ReopenLastPicker,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // When triggered from within another modal (e.g. the command palette), that
        // modal's dismissal is asynchronous, so defer the reveal until it has closed;
        // otherwise a modal would still be active and the reveal would be a no-op.
        cx.defer_in(window, |workspace, window, cx| {
            workspace.modal_layer.update(cx, |modal_layer, cx| {
                modal_layer.reveal_stashed_modal(window, cx);
            });
        });
    }

    pub fn toggle_status_toast<V: ToastView>(&mut self, entity: Entity<V>, cx: &mut App) {
        self.toast_layer
            .update(cx, |toast_layer, cx| toast_layer.toggle_toast(cx, entity))
    }

    pub fn mode(&self) -> WorkspaceMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: WorkspaceMode, window: &mut Window, cx: &mut Context<Self>) {
        if mode == WorkspaceMode::Central && !self.ensure_central_view(window, cx) {
            return;
        }
        let changed = self.mode != mode;
        self.mode = mode;
        self.mode_chosen = true;
        match mode {
            WorkspaceMode::Central => {
                if let Some((_, focus_handle)) = &self.central_view {
                    window.focus(focus_handle, cx);
                }
            }
            WorkspaceMode::Code => {
                if changed {
                    window.focus(&self.active_pane.focus_handle(cx), cx);
                }
            }
        }
        self.persist_mode(cx);
        cx.notify();
    }

    fn ensure_central_view(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.central_view.is_some() {
            return true;
        }
        let Some(factory) = cx
            .try_global::<GlobalCentralViewFactory>()
            .map(|factory| factory.0.clone())
        else {
            return false;
        };
        self.central_view = Some(factory(self.weak_self.clone(), window, cx));
        true
    }

    fn persist_mode(&self, cx: &mut Context<Self>) {
        let Some(database_id) = self.database_id() else {
            return;
        };
        let db = WorkspaceDb::global(cx);
        let mode = self.mode.as_str().to_string();
        cx.background_spawn(async move { db.set_workspace_mode(database_id, Some(mode)).await })
            .detach_and_log_err(cx);
    }

    fn restore_mode(
        &mut self,
        workspace_id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode_chosen {
            return;
        }
        let saved = WorkspaceDb::global(cx)
            .workspace_mode(workspace_id)
            .log_err()
            .flatten()
            .flatten()
            .and_then(|mode| WorkspaceMode::from_str(&mode));
        if saved == Some(WorkspaceMode::Central) && self.ensure_central_view(window, cx) {
            self.mode = WorkspaceMode::Central;
            cx.notify();
        }
    }

    fn visible_central_view(&self) -> Option<AnyView> {
        if self.mode != WorkspaceMode::Central {
            return None;
        }
        self.central_view.as_ref().map(|(view, _)| view.clone())
    }

    fn show_central(&mut self, _: &ShowCentral, window: &mut Window, cx: &mut Context<Self>) {
        self.set_mode(WorkspaceMode::Central, window, cx);
    }

    fn show_code(&mut self, _: &ShowCode, window: &mut Window, cx: &mut Context<Self>) {
        self.set_mode(WorkspaceMode::Code, window, cx);
    }

    fn toggle_mode(&mut self, _: &ToggleMode, window: &mut Window, cx: &mut Context<Self>) {
        let mode = match self.mode {
            WorkspaceMode::Central => WorkspaceMode::Code,
            WorkspaceMode::Code => WorkspaceMode::Central,
        };
        self.set_mode(mode, window, cx);
    }

    pub fn toggle_centered_layout(
        &mut self,
        _: &ToggleCenteredLayout,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.centered_layout = !self.centered_layout;
        if let Some(database_id) = self.database_id() {
            let db = WorkspaceDb::global(cx);
            let centered_layout = self.centered_layout;
            cx.background_spawn(async move {
                db.set_centered_layout(database_id, centered_layout).await
            })
            .detach_and_log_err(cx);
        }
        cx.notify();
    }

    pub fn clear_bookmarks(&mut self, _: &ClearBookmarks, _: &mut Window, cx: &mut Context<Self>) {
        self.project()
            .read(cx)
            .bookmark_store()
            .update(cx, |bookmark_store, cx| {
                bookmark_store.clear_bookmarks(cx);
            });
    }

    pub fn toggle_editor_zoom(
        &mut self,
        _: &ToggleEditorZoom,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.zoomed.is_some() {
            self.active_pane.update(cx, |pane, cx| {
                pane.set_zoomed(false, cx);
            });
            self.zoomed = None;
            self.zoomed_position = None;
            cx.emit(Event::ZoomChanged);
        }

        if let Some(maximized) = self.maximized_pane.take() {
            if maximized.upgrade().as_ref() == Some(&self.active_pane) {
                cx.notify();
                return;
            }
        }

        self.maximized_pane = Some(self.active_pane.downgrade());
        window.focus(&self.active_pane.focus_handle(cx), cx);
        cx.notify();
    }

    pub fn is_pane_maximized(&self) -> bool {
        self.maximized_pane.is_some()
    }

    fn adjust_padding(padding: Option<f32>) -> f32 {
        padding
            .unwrap_or(CenteredPaddingSettings::default().0)
            .clamp(
                CenteredPaddingSettings::MIN_PADDING,
                CenteredPaddingSettings::MAX_PADDING,
            )
    }

    /// A zoomed bottom dock only grows vertically: it takes the center column's whole height,
    /// hiding the editor, while the side docks and the status bar stay in place.
    pub(crate) fn bottom_dock_zoomed_inline(&self, _cx: &App) -> bool {
        self.zoomed_position == Some(DockPosition::Bottom) && !self.in_scene()
    }

    fn render_dock(
        &self,
        position: DockPosition,
        dock: &Entity<Dock>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let zoomed_inline = position == DockPosition::Bottom && self.bottom_dock_zoomed_inline(cx);
        if self.zoomed_position == Some(position) && !zoomed_inline {
            return None;
        }

        let dock_is_open = dock.read(cx).is_open();
        let leader_border = if dock_is_open {
            dock.read(cx).active_panel().and_then(|panel| {
                let pane = panel.pane(cx)?;
                let follower_states = &self.follower_states;
                leader_border_for_pane(follower_states, &pane, window, cx)
            })
        } else {
            None
        };

        // Expose each open dock as a landmark region so assistive technology
        // can navigate to it, and so region navigation announces it. While a
        // screen reader is active the wrapper is also the focus target for
        // region navigation (it carries the landmark role and label), so
        // focusing it announces the region instead of falling back to the whole
        // window. We only make it focusable in that case so it never adds a
        // hitbox or intercepts mouse focus for other users.
        let (dock_element_id, dock_label) = match position {
            DockPosition::Left => ("left-dock", "Left dock"),
            DockPosition::Bottom => ("bottom-dock", "Bottom dock"),
            DockPosition::Devices => ("devices-dock", "Devices dock"),
            DockPosition::Right => ("right-dock", "Right dock"),
        };
        let a11y_active = window.is_a11y_active();
        let left_title_bar = if position == DockPosition::Left && dock_is_open {
            self.titlebar_item.clone().map(|item| {
                div()
                    .id("titlebar-region")
                    .track_focus(&self.titlebar_focus_handle)
                    .tab_group()
                    .role(gpui::Role::Toolbar)
                    .aria_label("Title bar")
                    .on_key_down(cx.listener(
                        |workspace, event: &gpui::KeyDownEvent, window, cx| {
                            if event.keystroke.modifiers.modified() {
                                return;
                            }
                            match event.keystroke.key.as_str() {
                                "right" => {
                                    workspace.move_titlebar_item_focus(true, window, cx);
                                    cx.stop_propagation();
                                }
                                "left" => {
                                    workspace.move_titlebar_item_focus(false, window, cx);
                                    cx.stop_propagation();
                                }
                                _ => {}
                            }
                        },
                    ))
                    .w_full()
                    .flex_none()
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .child(item)
                    .into_any_element()
            })
        } else {
            None
        };
        let mode_switch = (position == DockPosition::Left
            && dock_is_open
            && cx.has_global::<GlobalCentralViewFactory>())
        .then(|| {
            div()
                .w_full()
                .flex_none()
                .p_2()
                .child(render_mode_switch(self.mode, &self.focus_handle(cx), cx).w_full())
        });
        let dock_content = if matches!(
            position,
            DockPosition::Left | DockPosition::Devices | DockPosition::Right
        ) {
            div()
                .flex()
                .flex_col()
                .size_full()
                .children(left_title_bar)
                .children(mode_switch)
                .child(div().flex_1().min_h_0().child(dock.clone()))
                .into_any_element()
        } else {
            dock.clone().into_any_element()
        };

        let panel_draws_own_cards = dock
            .read(cx)
            .visible_panel()
            .is_some_and(|panel| panel.draws_own_cards(cx));
        let mut container = div()
            .id(dock_element_id)
            .when(dock_is_open, |this| {
                // Every card is inset by half the card gap, so two neighbouring cards end up a
                // full gap apart and the outermost ones a full gap from the window edge once the
                // window container adds its own half-gap padding.
                this.m(pane_group::workspace_card_gap(cx) / 2.).when(
                    !panel_draws_own_cards,
                    |this| {
                        this.workspace_card(cx)
                            .bg(cx.theme().colors().panel_background)
                    },
                )
            })
            .when(dock_is_open, |this| {
                this.role(gpui::Role::Complementary)
                    .aria_label(dock_label)
                    .when(a11y_active, |this| {
                        this.track_focus(self.region_focus_handles.dock(position))
                    })
            })
            .flex()
            .when(
                matches!(
                    position,
                    DockPosition::Left | DockPosition::Devices | DockPosition::Right
                ),
                |this| this.flex_col(),
            )
            .overflow_hidden()
            .flex_none()
            .child(dock_content)
            .children(leader_border);

        // Apply sizing only when the dock is open. When closed the dock is still
        // included in the element tree so its focus handle remains mounted — without
        // this, toggle_panel_focus cannot focus the panel when the dock is closed.
        let dock = dock.read(cx);
        if let Some(panel) = dock.visible_panel() {
            let size_state = dock.stored_panel_size_state(panel.as_ref());
            let min_size = panel.min_size(window, cx);
            if position.axis() == Axis::Horizontal {
                let use_flexible =
                    dock::panel_uses_flexible_width(position, panel.as_ref(), window, cx);
                let flex_grow = if use_flexible {
                    size_state
                        .and_then(|state| state.flex)
                        .or_else(|| self.default_dock_flex(position))
                } else {
                    None
                };
                if let Some(grow) = flex_grow {
                    let grow = (grow / self.center_full_height_column_count()).max(0.001);
                    let style = container.style();
                    style.flex_grow = Some(grow);
                    style.flex_shrink = Some(1.0);
                    style.flex_basis = Some(relative(0.).into());
                } else {
                    let size = size_state
                        .and_then(|state| state.size)
                        .unwrap_or_else(|| panel.default_size(window, cx));
                    container = container.w(size);
                    // Allow the fixed-width dock to shrink when there isn't
                    // enough space (e.g. when the sidebar is open). The
                    // stored size is preserved so the dock expands back
                    // when space becomes available.
                    let style = container.style();
                    style.flex_shrink = Some(1.0);
                }
                if let Some(min) = min_size {
                    container = container.min_w(min);
                }
            } else if zoomed_inline {
                // Covers the editor rather than replacing it: the center panes stay rendered,
                // so they still get the focus events that dismiss the zoom when one of them
                // is focused, like a file opened from the project panel.
                container = container.absolute().inset_0().occlude();
            } else {
                let size = size_state
                    .and_then(|state| state.size)
                    .unwrap_or_else(|| panel.default_size(window, cx));
                container = container.h(size);
            }
        }

        Some(container)
    }

    /// Returns the currently-visible major window regions ("parts"), in a stable
    /// cyclic order: title bar, left dock, editor, right dock, bottom dock,
    /// status bar. Closed docks are skipped. Used by
    /// [`FocusNextPart`]/[`FocusPreviousPart`] so keyboard and screen-reader
    /// users can move between regions without a mouse.
    fn focusable_parts(&self, cx: &App) -> Vec<FocusablePart> {
        // The interactive focus target inside an open dock: the active panel, or
        // the dock itself as a fallback. This is what region navigation focuses
        // when no screen reader is active (preserving the previous behavior).
        fn dock_content_handle(dock: &Entity<Dock>, cx: &App) -> FocusHandle {
            let dock = dock.read(cx);
            dock.active_panel()
                .map(|panel| panel.activation_focus_handle(cx))
                .unwrap_or_else(|| dock.focus_handle(cx))
        }

        let dock_part = |dock: &Entity<Dock>, wrapper: &FocusHandle| {
            dock.read(cx)
                .is_open()
                .then(|| FocusablePart::landmark(wrapper.clone(), dock_content_handle(dock, cx)))
        };

        let mut parts = Vec::new();
        if self.titlebar_item.is_some() {
            // The title bar is an ARIA toolbar, so region navigation lands on
            // its first control rather than the toolbar container.
            parts.push(FocusablePart::toolbar(self.titlebar_focus_handle.clone()));
        }
        parts.extend(dock_part(
            &self.left_dock,
            &self.region_focus_handles.left_dock,
        ));

        let center_pane = self
            .last_active_center_pane
            .as_ref()
            .and_then(|pane| pane.upgrade())
            .unwrap_or_else(|| self.center.first_pane());
        parts.push(FocusablePart::landmark(
            self.region_focus_handles.editor.clone(),
            center_pane.read(cx).focus_handle(cx),
        ));

        parts.extend(dock_part(
            &self.right_dock,
            &self.region_focus_handles.right_dock,
        ));
        parts.extend(dock_part(
            &self.bottom_dock,
            &self.region_focus_handles.bottom_dock,
        ));
        // The status bar is an ARIA toolbar, so region navigation lands on its
        // first control rather than the toolbar container.
        parts.push(FocusablePart::toolbar(
            self.status_bar.read(cx).focus_handle(cx),
        ));
        parts
    }

    /// Moves focus to the next (or previous) visible window region. See
    /// [`FocusNextPart`].
    fn move_part_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let parts = self.focusable_parts(cx);
        if parts.is_empty() {
            return;
        }
        let current = parts
            .iter()
            .position(|part| part.contains_focused(window, cx));
        let next_index = match current {
            Some(index) if forward => (index + 1) % parts.len(),
            Some(index) => (index + parts.len() - 1) % parts.len(),
            None => 0,
        };
        let part = &parts[next_index];
        match &part.behavior {
            PartBehavior::Toolbar => {
                // The ARIA toolbar pattern requires focus to rest on the first
                // control, not the container. Focusing the tab-group container
                // and advancing descends into its first control; if the toolbar
                // has no focusable control, restore focus to the container so
                // navigation doesn't escape into an unrelated region.
                let container = part.container.clone();
                window.focus(&container, cx);
                window.focus_next(cx);
                let landed_inside = window
                    .focused(cx)
                    .is_some_and(|handle| container.contains(&handle, window));
                if !landed_inside {
                    window.focus(&container, cx);
                }
            }
            PartBehavior::Landmark { content } => {
                // Only redirect to the (otherwise non-focusable) wrapper when a
                // screen reader is active, so it is announced as a landmark.
                // Without a screen reader, focus the interactive content so
                // sighted keyboard users land somewhere usable, unchanged from
                // before this feature existed.
                if window.is_a11y_active() {
                    window.focus(&part.container, cx);
                } else {
                    window.focus(content, cx);
                }
            }
        }
        cx.notify();
    }

    /// Moves focus between the interactive controls within the title bar
    /// toolbar in response to arrow keys. Navigation is clamped to the title
    /// bar so arrows move between items and stop at the ends (ARIA toolbar
    /// semantics); Tab is still used to leave the toolbar.
    fn move_titlebar_item_focus(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous = window.focused(cx);
        if forward {
            window.focus_next(cx);
        } else {
            window.focus_prev(cx);
        }
        let landed_in_titlebar = window
            .focused(cx)
            .is_some_and(|handle| self.titlebar_focus_handle.contains(&handle, window));
        // If Tab navigation wandered out of the toolbar, restore the previous
        // item so the ends of the toolbar act as stops rather than exits.
        if !landed_in_titlebar && let Some(previous) = previous {
            window.focus(&previous, cx);
        }
        cx.notify();
    }

    /// Renders the center pane group wrapped in a `Main` landmark so assistive
    /// technology recognizes the editor as the main region and can navigate to
    /// it. While a screen reader is active the wrapper is also the focus target
    /// for region navigation (it carries the landmark role and label), so
    /// focusing it announces "Editor" instead of falling back to the whole
    /// window. We only make it focusable in that case so it never adds a hitbox
    /// or intercepts mouse focus for other users.
    fn render_center(
        &self,
        render_cx: &PaneRenderContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let edge_drop = self
            .center_edge_drop
            .filter(|_| cx.has_active_drag() && matches!(self.center.root, Member::Axis(_)));
        div()
            .id("editor-region")
            .role(gpui::Role::Main)
            .aria_label("Editor")
            .when(window.is_a11y_active(), |this| {
                this.track_focus(&self.region_focus_handles.editor)
            })
            .relative()
            .size_full()
            .p(pane_group::workspace_card_gap(cx) / 2.)
            .on_drag_move::<DraggedTab>(cx.listener(Self::handle_center_edge_drag_move))
            .on_drag_move::<DraggedPane>(cx.listener(Self::handle_center_edge_drag_move))
            .child(self.center.render(
                self.zoomed.as_ref(),
                self.maximized_pane.as_ref(),
                render_cx,
                window,
                cx,
            ))
            .when_some(edge_drop, |this, direction| {
                this.child(render_center_edge_highlight(direction, cx))
                    .child(self.render_center_edge_drop_target(direction, cx))
            })
    }

    fn handle_center_edge_drag_move<T: 'static>(
        &mut self,
        event: &DragMoveEvent<T>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bounds = event.bounds;
        let position = event.event.position;
        let direction = if bounds.contains(&position) {
            SplitDirection::all()
                .into_iter()
                .map(|direction| {
                    let distance = match direction {
                        SplitDirection::Up => position.y - bounds.top(),
                        SplitDirection::Down => bounds.bottom() - position.y,
                        SplitDirection::Left => position.x - bounds.left(),
                        SplitDirection::Right => bounds.right() - position.x,
                    };
                    (direction, distance)
                })
                .filter(|(_, distance)| *distance <= CENTER_EDGE_DROP_SIZE)
                .min_by(|(_, a), (_, b)| f32::from(*a).total_cmp(&f32::from(*b)))
                .map(|(direction, _)| direction)
        } else {
            None
        };
        if direction != self.center_edge_drop {
            self.center_edge_drop = direction;
            cx.notify();
        }
    }

    /// The strip along the edge that receives the drop. It occludes the panes under it,
    /// so their own split targets stand down while the whole edge is the target.
    fn render_center_edge_drop_target(
        &self,
        direction: SplitDirection,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let strip = div()
            .id("center-edge-drop-target")
            .absolute()
            .occlude()
            .on_drop(cx.listener(|this, dragged_tab: &DraggedTab, window, cx| {
                this.drop_tab_at_center_edge(dragged_tab, window, cx)
            }))
            .on_drop(cx.listener(|this, dragged_pane: &DraggedPane, _, cx| {
                this.drop_pane_at_center_edge(dragged_pane, cx)
            }));
        match direction {
            SplitDirection::Up => strip.top_0().left_0().right_0().h(CENTER_EDGE_DROP_SIZE),
            SplitDirection::Down => strip.bottom_0().left_0().right_0().h(CENTER_EDGE_DROP_SIZE),
            SplitDirection::Left => strip.top_0().bottom_0().left_0().w(CENTER_EDGE_DROP_SIZE),
            SplitDirection::Right => strip.top_0().bottom_0().right_0().w(CENTER_EDGE_DROP_SIZE),
        }
    }

    fn drop_tab_at_center_edge(
        &mut self,
        dragged_tab: &DraggedTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(direction) = self.center_edge_drop.take() else {
            return;
        };
        let from_pane = dragged_tab.pane.clone();
        let item_id = dragged_tab.item.item_id();
        // Dropping runs inside the pane's own event handling; the tree changes afterwards.
        cx.defer_in(window, move |workspace, window, cx| {
            let new_pane = workspace.insert_pane_at_center_edge(
                direction,
                from_pane.read(cx).hosts_panels,
                window,
                cx,
            );
            move_item(&from_pane, &new_pane, item_id, 0, true, window, cx);
        });
    }

    fn drop_pane_at_center_edge(&mut self, dragged_pane: &DraggedPane, cx: &mut Context<Self>) {
        let Some(direction) = self.center_edge_drop.take() else {
            return;
        };
        if self
            .center
            .move_to_border(&dragged_pane.pane, direction, cx)
            .log_err()
            .unwrap_or(false)
        {
            cx.notify();
        }
    }

    /// Adds an empty pane along a whole edge of the center, next to every other pane.
    pub fn insert_pane_at_center_edge(
        &mut self,
        direction: SplitDirection,
        hosts_panels: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Pane> {
        let new_pane = if hosts_panels {
            self.add_panel_pane(window, cx)
        } else {
            self.add_pane(window, cx)
        };
        self.center.insert_pane_at_border(&new_pane, direction, cx);
        cx.notify();
        new_pane
    }

    pub fn for_window(window: &Window, cx: &App) -> Option<Entity<Workspace>> {
        window
            .root::<MultiWorkspace>()
            .flatten()
            .map(|multi_workspace| multi_workspace.read(cx).workspace().clone())
    }

    pub fn zoomed_item(&self) -> Option<&AnyWeakView> {
        self.zoomed.as_ref()
    }

    pub fn activate_next_window(&mut self, cx: &mut Context<Self>) {
        let Some(current_window_id) = cx.active_window().map(|a| a.window_id()) else {
            return;
        };
        let windows = cx.windows();
        let next_window =
            SystemWindowTabController::get_next_tab_group_window(cx, current_window_id).or_else(
                || {
                    windows
                        .iter()
                        .cycle()
                        .skip_while(|window| window.window_id() != current_window_id)
                        .nth(1)
                },
            );

        if let Some(window) = next_window {
            window
                .update(cx, |_, window, _| window.activate_window())
                .ok();
        }
    }

    pub fn activate_previous_window(&mut self, cx: &mut Context<Self>) {
        let Some(current_window_id) = cx.active_window().map(|a| a.window_id()) else {
            return;
        };
        let windows = cx.windows();
        let prev_window =
            SystemWindowTabController::get_prev_tab_group_window(cx, current_window_id).or_else(
                || {
                    windows
                        .iter()
                        .rev()
                        .cycle()
                        .skip_while(|window| window.window_id() != current_window_id)
                        .nth(1)
                },
            );

        if let Some(window) = prev_window {
            window
                .update(cx, |_, window, _| window.activate_window())
                .ok();
        }
    }

    pub fn cancel(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if cx.stop_active_drag(window) {
        } else if let Some((notification_id, _)) = self.notifications.pop() {
            dismiss_app_notification(&notification_id, cx);
        } else {
            cx.propagate();
        }
    }

    pub fn resize_dock(
        &mut self,
        dock_pos: DockPosition,
        new_size: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match dock_pos {
            DockPosition::Left => self.resize_left_dock(new_size, window, cx),
            DockPosition::Bottom => self.resize_bottom_dock(new_size, window, cx),
            DockPosition::Devices => self.resize_devices_dock(new_size, window, cx),
            DockPosition::Right => self.resize_right_dock(new_size, window, cx),
        }
    }

    fn resize_left_dock(&mut self, new_size: Pixels, window: &mut Window, cx: &mut App) {
        let workspace_width = self.bounds.size.width;
        let mut size = new_size.min(workspace_width - RESIZE_HANDLE_SIZE);

        let devices_dock_size = self.dock_width(&self.devices_dock, window, cx);
        let right_dock_size = self.dock_width(&self.right_dock, window, cx);
        if devices_dock_size + right_dock_size + size > workspace_width {
            size = workspace_width - devices_dock_size - right_dock_size;
        }

        let flex_grow = self.dock_flex_for_size(DockPosition::Left, size, window, cx);
        self.left_dock.update(cx, |left_dock, cx| {
            left_dock.resize_panel_sizes(Some(size), flex_grow, window, cx);
        });
    }

    fn resize_devices_dock(&mut self, new_size: Pixels, window: &mut Window, cx: &mut App) {
        let workspace_width = self.bounds.size.width;
        let right_dock_size = self.dock_width(&self.right_dock, window, cx);
        let left_dock_size = self.dock_width(&self.left_dock, window, cx);
        let size =
            new_size.min(workspace_width - left_dock_size - right_dock_size - RESIZE_HANDLE_SIZE);
        self.devices_dock.update(cx, |devices_dock, cx| {
            devices_dock.resize_active_panel(Some(size.max(RESIZE_HANDLE_SIZE)), None, window, cx);
        });
    }

    fn resize_right_dock(&mut self, new_size: Pixels, window: &mut Window, cx: &mut App) {
        let workspace_width = self.bounds.size.width;
        let left_dock_size = self.dock_width(&self.left_dock, window, cx);
        let devices_dock_size = self.dock_width(&self.devices_dock, window, cx);
        let size =
            new_size.min(workspace_width - left_dock_size - devices_dock_size - RESIZE_HANDLE_SIZE);
        let flex_grow = self.dock_flex_for_size(DockPosition::Right, size, window, cx);
        self.right_dock.update(cx, |right_dock, cx| {
            right_dock.resize_panel_sizes(Some(size), flex_grow, window, cx);
        });
    }

    fn dock_width(&self, dock: &Entity<Dock>, window: &Window, cx: &App) -> Pixels {
        dock.read_with(cx, |dock, cx| {
            dock.is_open()
                .then(|| dock.stored_active_panel_size(window, cx))
                .flatten()
                .unwrap_or(Pixels::ZERO)
        })
    }

    fn resize_bottom_dock(&mut self, new_size: Pixels, window: &mut Window, cx: &mut App) {
        let size = new_size.min(self.bounds.bottom() - RESIZE_HANDLE_SIZE - self.bounds.top());
        self.bottom_dock.update(cx, |bottom_dock, cx| {
            bottom_dock.resize_panel_sizes(Some(size), None, window, cx);
        });
    }

    fn toggle_edit_predictions_all_files(
        &mut self,
        _: &ToggleEditPrediction,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fs = self.project().read(cx).fs().clone();
        let show_edit_predictions = all_language_settings(None, cx).show_edit_predictions(None, cx);
        update_settings_file(fs, cx, move |file, _| {
            file.project.all_languages.defaults.show_edit_predictions = Some(!show_edit_predictions)
        });
    }

    fn toggle_theme_mode(
        &mut self,
        _: &ToggleThemeMode,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current_mode = ThemeSettings::get_global(cx).theme.mode();
        let next_mode = match current_mode {
            Some(theme_settings::ThemeAppearanceMode::Light) => {
                theme_settings::ThemeAppearanceMode::Dark
            }
            Some(theme_settings::ThemeAppearanceMode::Dark) => {
                theme_settings::ThemeAppearanceMode::Light
            }
            Some(theme_settings::ThemeAppearanceMode::System) | None => {
                match cx.theme().appearance() {
                    theme::Appearance::Light => theme_settings::ThemeAppearanceMode::Dark,
                    theme::Appearance::Dark => theme_settings::ThemeAppearanceMode::Light,
                }
            }
        };

        let fs = self.project().read(cx).fs().clone();
        settings::update_settings_file(fs, cx, move |settings, _cx| {
            theme_settings::set_mode(settings, next_mode);
        });
    }

    pub fn show_worktree_trust_security_modal(
        &mut self,
        toggle: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if toggle {
            self.worktree_trust_prompt_check = None;
        }
        if let Some(security_modal) = self.active_modal::<SecurityModal>(cx) {
            if toggle {
                security_modal.update(cx, |security_modal, cx| {
                    security_modal.dismiss(cx);
                })
            } else {
                security_modal.update(cx, |security_modal, cx| {
                    security_modal.refresh_restricted_paths(cx);
                });
            }
        } else if toggle {
            self.open_worktree_trust_security_modal(window, cx);
        } else {
            self.check_worktree_trust_prompt(window, cx);
        }
    }

    pub fn inherit_restricted_worktrees(
        &mut self,
        source_workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        if source_workspace.entity_id() == cx.entity_id() {
            return Task::ready(());
        }
        let Some((source_paths, source_connection_identity)) =
            source_workspace.read(cx).restricted_worktree_paths(cx)
        else {
            return Task::ready(());
        };
        let Some((restricted_paths, connection_identity)) = self.restricted_worktree_paths(cx)
        else {
            return Task::ready(());
        };

        let db = WorkspaceDb::global(cx);
        cx.spawn_in(window, async move |workspace, cx| {
            let source_has_undecided_worktrees = db
                .has_undecided_restricted_worktrees(source_paths, source_connection_identity)
                .await
                .log_err()
                .unwrap_or(true);
            if source_has_undecided_worktrees {
                return;
            }
            db.keep_worktrees_restricted(restricted_paths, connection_identity);
            workspace
                .update(cx, |workspace, cx| {
                    workspace.worktree_trust_prompt_check = None;
                    if let Some(security_modal) = workspace.active_modal::<SecurityModal>(cx) {
                        security_modal.update(cx, |security_modal, cx| {
                            security_modal.dismiss_inherited_restriction(cx);
                        });
                    }
                })
                .ok();
        })
    }

    fn restricted_worktree_paths(
        &self,
        cx: &App,
    ) -> Option<(Vec<Arc<Path>>, Option<RemoteConnectionIdentity<'static>>)> {
        let trusted_worktrees = TrustedWorktrees::try_get_global(cx)?;
        let project = self.project().read(cx);
        let restricted_paths = trusted_worktrees
            .read(cx)
            .restricted_worktrees(&project.worktree_store(), cx)
            .into_iter()
            .map(|(_, abs_path)| abs_path)
            .collect::<Vec<_>>();
        if restricted_paths.is_empty() {
            return None;
        }
        let connection_identity = project
            .remote_connection_identity(cx)
            .map(RemoteConnectionIdentity::into_owned);
        Some((restricted_paths, connection_identity))
    }

    fn check_worktree_trust_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((restricted_paths, connection_identity)) = self.restricted_worktree_paths(cx)
        else {
            return;
        };

        let db = WorkspaceDb::global(cx);
        self.worktree_trust_prompt_check = Some(cx.spawn_in(window, async move |workspace, cx| {
            let has_undecided_worktrees = db
                .has_undecided_restricted_worktrees(restricted_paths, connection_identity)
                .await
                .log_err()
                .unwrap_or(true);
            if has_undecided_worktrees {
                workspace
                    .update_in(cx, |workspace, window, cx| {
                        if workspace.active_modal::<SecurityModal>(cx).is_none() {
                            workspace.open_worktree_trust_security_modal(window, cx);
                        }
                    })
                    .ok();
            }
        }));
    }

    fn open_worktree_trust_security_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let has_restricted_worktrees = TrustedWorktrees::has_restricted_worktrees(
            &self.project().read(cx).worktree_store(),
            cx,
        );
        if has_restricted_worktrees {
            let project = self.project().read(cx);
            let remote_host = project
                .remote_connection_identity(cx)
                .map(RemoteConnectionIdentity::into_owned);
            let worktree_store = project.worktree_store().downgrade();
            let home_dir_task = if project.is_local() {
                Task::ready(std::env::home_dir())
            } else {
                let resolve_task = project.resolve_abs_path("~", cx);
                cx.spawn(async |_, _| {
                    let resolved_path = resolve_task
                        .await
                        .and_then(|path| path.into_abs_path())
                        .map(PathBuf::from);
                    resolved_path
                })
            };
            self.toggle_modal(window, cx, |window, cx| {
                SecurityModal::new(worktree_store, remote_host, home_dir_task, window, cx)
            });
        }
    }
}

fn project_window_title(project: &Project, cx: &App) -> String {
    let mut title = String::new();

    for (index, worktree) in project.visible_worktrees(cx).enumerate() {
        let name = worktree.read(cx).root_name_str();
        if index > 0 {
            title.push_str(", ");
        }
        title.push_str(name);
    }

    if title.is_empty() {
        // Keep the default untitled-window text instead of showing a blank title.
        "empty project".to_string()
    } else {
        title
    }
}

pub trait AnyActiveCall {
    fn entity(&self) -> AnyEntity;
    fn is_in_room(&self, _: &App) -> bool;
    fn room_id(&self, _: &App) -> Option<u64>;
    fn channel_id(&self, _: &App) -> Option<ChannelId>;
    fn hang_up(&self, _: &mut App) -> Task<Result<()>>;
    fn unshare_project(&self, _: Entity<Project>, _: &mut App) -> Result<()>;
    fn remote_participant_for_peer_id(&self, _: PeerId, _: &App) -> Option<RemoteCollaborator>;
    fn is_sharing_project(&self, _: &App) -> bool;
    fn is_sharing_screen(&self, _: &App) -> bool;
    fn has_remote_participants(&self, _: &App) -> bool;
    fn local_participant_is_guest(&self, _: &App) -> bool;
    fn client(&self, _: &App) -> Arc<Client>;
    fn share_on_join(&self, _: &App) -> bool;
    fn join_channel(&self, _: ChannelId, _: &mut App) -> Task<Result<bool>>;
    fn room_update_completed(&self, _: &mut App) -> Task<()>;
    fn most_active_project(&self, _: &App) -> Option<(u64, u64)>;
    fn share_project(&self, _: Entity<Project>, _: &mut App) -> Task<Result<u64>>;
    fn join_project(
        &self,
        _: u64,
        _: Arc<LanguageRegistry>,
        _: Arc<dyn Fs>,
        _: &mut App,
    ) -> Task<Result<Entity<Project>>>;
    fn peer_id_for_user_in_room(&self, _: u64, _: &App) -> Option<PeerId>;
    fn subscribe(
        &self,
        _: &mut Window,
        _: &mut Context<Workspace>,
        _: Box<dyn Fn(&mut Workspace, &ActiveCallEvent, &mut Window, &mut Context<Workspace>)>,
    ) -> Subscription;
    fn create_shared_screen(
        &self,
        _: PeerId,
        _: &Entity<Pane>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<Entity<SharedScreen>>;
    fn peer_ids_with_video_tracks(&self, _: &App) -> Vec<PeerId>;
}

#[derive(Clone)]
pub struct GlobalAnyActiveCall(pub Arc<dyn AnyActiveCall>);
impl Global for GlobalAnyActiveCall {}

impl GlobalAnyActiveCall {
    pub(crate) fn try_global(cx: &App) -> Option<&Self> {
        cx.try_global()
    }

    pub(crate) fn global(cx: &App) -> &Self {
        cx.global()
    }
}

/// Workspace-local view of a remote participant's location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParticipantLocation {
    SharedProject { project_id: u64 },
    UnsharedProject,
    External,
}

impl ParticipantLocation {
    pub fn from_proto(location: Option<proto::ParticipantLocation>) -> Result<Self> {
        match location
            .and_then(|l| l.variant)
            .context("participant location was not provided")?
        {
            proto::participant_location::Variant::SharedProject(project) => {
                Ok(Self::SharedProject {
                    project_id: project.id,
                })
            }
            proto::participant_location::Variant::UnsharedProject(_) => Ok(Self::UnsharedProject),
            proto::participant_location::Variant::External(_) => Ok(Self::External),
        }
    }
}
/// Workspace-local view of a remote collaborator's state.
/// This is the subset of `call::RemoteParticipant` that workspace needs.
#[derive(Clone)]
pub struct RemoteCollaborator {
    pub user: Arc<User>,
    pub peer_id: PeerId,
    pub location: ParticipantLocation,
    pub participant_index: ParticipantIndex,
}

pub enum ActiveCallEvent {
    ParticipantLocationChanged { participant_id: PeerId },
    RemoteVideoTracksChanged { participant_id: PeerId },
    LocalScreenShareStarted,
    LocalScreenShareStopped,
    RoomLeft,
}

fn leader_border_for_pane(
    follower_states: &HashMap<CollaboratorId, FollowerState>,
    pane: &Entity<Pane>,
    _: &Window,
    cx: &App,
) -> Option<Div> {
    let (leader_id, _follower_state) = follower_states.iter().find_map(|(leader_id, state)| {
        if state.pane() == pane {
            Some((*leader_id, state))
        } else {
            None
        }
    })?;

    let mut leader_color = match leader_id {
        CollaboratorId::PeerId(leader_peer_id) => {
            let leader = GlobalAnyActiveCall::try_global(cx)?
                .0
                .remote_participant_for_peer_id(leader_peer_id, cx)?;

            cx.theme()
                .players()
                .color_for_participant(leader.participant_index.0)
                .cursor
        }
        CollaboratorId::Agent => cx.theme().players().agent().cursor,
    };
    leader_color.fade_out(0.3);
    Some(
        div()
            .absolute()
            .size_full()
            .left_0()
            .top_0()
            .border_2()
            .border_color(leader_color),
    )
}

fn window_bounds_env_override() -> Option<Bounds<Pixels>> {
    ASYLUM_WINDOW_POSITION
        .zip(*ASYLUM_WINDOW_SIZE)
        .map(|(position, size)| Bounds {
            origin: position,
            size,
        })
}

struct StopRestoringOnDrop {
    restoring_workspace: Rc<Cell<bool>>,
    restoring_from: Rc<RefCell<Option<SerializedWorkspace>>>,
}

impl Drop for StopRestoringOnDrop {
    fn drop(&mut self) {
        self.restoring_workspace.set(false);
        self.restoring_from.borrow_mut().take();
    }
}

fn open_items(
    workspace: &mut Workspace,
    serialized_workspace: Option<SerializedWorkspace>,
    mut project_paths_to_open: Vec<(PathBuf, Option<ProjectPath>)>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> impl 'static + Future<Output = Result<Vec<Option<Result<Box<dyn ItemHandle>>>>>> + use<> {
    let restoring = serialized_workspace
        .as_ref()
        .filter(|_| workspace.keeps_saved_state_while_restoring)
        .map(|serialized_workspace| {
            workspace.restoring_workspace.set(true);
            workspace
                .restoring_from
                .replace(Some(serialized_workspace.clone()));
            StopRestoringOnDrop {
                restoring_workspace: workspace.restoring_workspace.clone(),
                restoring_from: workspace.restoring_from.clone(),
            }
        });
    let restored_items = serialized_workspace.map(|serialized_workspace| {
        Workspace::load_workspace(
            serialized_workspace,
            project_paths_to_open
                .iter()
                .map(|(_, project_path)| project_path)
                .cloned()
                .collect(),
            window,
            cx,
        )
    });

    cx.spawn_in(window, async move |workspace, cx| {
        let _restoring = restoring;
        let mut opened_items = Vec::with_capacity(project_paths_to_open.len());

        if let Some(restored_items) = restored_items {
            let restored_items = restored_items.await?;

            let restored_project_paths = restored_items
                .iter()
                .filter_map(|item| {
                    cx.update(|_, cx| item.as_ref()?.project_path(cx))
                        .ok()
                        .flatten()
                })
                .collect::<HashSet<_>>();

            for restored_item in restored_items {
                opened_items.push(restored_item.map(Ok));
            }

            project_paths_to_open
                .iter_mut()
                .for_each(|(_, project_path)| {
                    if let Some(project_path_to_open) = project_path
                        && restored_project_paths.contains(project_path_to_open)
                    {
                        *project_path = None;
                    }
                });
        } else {
            for _ in 0..project_paths_to_open.len() {
                opened_items.push(None);
            }
        }
        assert!(opened_items.len() == project_paths_to_open.len());

        let tasks =
            project_paths_to_open
                .into_iter()
                .enumerate()
                .map(|(ix, (abs_path, project_path))| {
                    let workspace = workspace.clone();
                    cx.spawn(async move |cx| {
                        let file_project_path = project_path?;
                        let abs_path_task = workspace.update(cx, |workspace, cx| {
                            workspace.project().update(cx, |project, cx| {
                                project.resolve_abs_path(abs_path.to_string_lossy().as_ref(), cx)
                            })
                        });

                        // We only want to open file paths here. If one of the items
                        // here is a directory, it was already opened further above
                        // with a `find_or_create_worktree`.
                        if let Ok(task) = abs_path_task
                            && task.await.is_none_or(|p| p.is_file())
                        {
                            return Some((
                                ix,
                                workspace
                                    .update_in(cx, |workspace, window, cx| {
                                        workspace.open_path(
                                            file_project_path,
                                            None,
                                            true,
                                            window,
                                            cx,
                                        )
                                    })
                                    .log_err()?
                                    .await,
                            ));
                        }
                        None
                    })
                });

        let tasks = tasks.collect::<Vec<_>>();

        let tasks = futures::future::join_all(tasks);
        for (ix, path_open_result) in tasks.await.into_iter().flatten() {
            opened_items[ix] = Some(path_open_result);
        }

        Ok(opened_items)
    })
}

#[derive(Clone)]
enum ActivateInDirectionTarget {
    Pane(Entity<Pane>),
    Dock(Entity<Dock>),
    Sidebar(FocusHandle),
}

/// A focusable major window region used by region navigation
/// ([`FocusNextPart`]/[`FocusPreviousPart`]).
struct FocusablePart {
    /// The region's container/ancestor handle. For landmark regions this is the
    /// wrapper that carries the landmark role + label (and is only focusable
    /// while a screen reader is active); for toolbars it is the toolbar
    /// container.
    container: FocusHandle,
    behavior: PartBehavior,
}

enum PartBehavior {
    /// An ARIA toolbar (title bar, status bar). Region navigation focuses the
    /// container and descends to its first control, which is usable for
    /// everyone, so this is not gated on assistive technology.
    Toolbar,
    /// A landmark region (a dock or the editor). The wrapper carries the
    /// landmark role + label, so when a screen reader is active we focus it so
    /// it is announced. Otherwise we focus the interactive `content` so sighted
    /// keyboard users land on something usable, exactly as before - and the
    /// wrapper is left non-focusable so it never affects mouse focus.
    Landmark { content: FocusHandle },
}

impl FocusablePart {
    fn toolbar(container: FocusHandle) -> Self {
        Self {
            container,
            behavior: PartBehavior::Toolbar,
        }
    }

    fn landmark(wrapper: FocusHandle, content: FocusHandle) -> Self {
        Self {
            container: wrapper,
            behavior: PartBehavior::Landmark { content },
        }
    }

    /// Whether focus currently lies within this region. Checks both the wrapper
    /// (focused/ancestor when a screen reader is active) and, for landmarks, the
    /// interactive content (focused when a screen reader is not active, since
    /// the wrapper isn't in the focus tree then).
    fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        if self.container.contains_focused(window, cx) {
            return true;
        }
        match &self.behavior {
            PartBehavior::Landmark { content } => content.contains_focused(window, cx),
            PartBehavior::Toolbar => false,
        }
    }
}

/// Focus handles for the landmark region wrappers (the docks and the editor).
/// Region navigation ([`FocusNextPart`]/[`FocusPreviousPart`]) focuses these so
/// it lands on the wrapper that actually carries the landmark role and label
/// (e.g. `Main`/"Editor", `Complementary`/"Left dock"). Without them, region
/// navigation would focus an inner element that has no accessibility node, and
/// assistive technology would fall back to announcing the whole window.
struct RegionFocusHandles {
    left_dock: FocusHandle,
    bottom_dock: FocusHandle,
    devices_dock: FocusHandle,
    right_dock: FocusHandle,
    editor: FocusHandle,
}

impl RegionFocusHandles {
    fn new(cx: &mut App) -> Self {
        Self {
            left_dock: cx.focus_handle(),
            bottom_dock: cx.focus_handle(),
            devices_dock: cx.focus_handle(),
            right_dock: cx.focus_handle(),
            editor: cx.focus_handle(),
        }
    }

    fn dock(&self, position: DockPosition) -> &FocusHandle {
        match position {
            DockPosition::Left => &self.left_dock,
            DockPosition::Bottom => &self.bottom_dock,
            DockPosition::Devices => &self.devices_dock,
            DockPosition::Right => &self.right_dock,
        }
    }
}

fn notify_if_database_failed(window: WindowHandle<MultiWorkspace>, cx: &mut AsyncApp) {
    window
        .update(cx, |multi_workspace, _, cx| {
            let workspace = multi_workspace.workspace().clone();
            workspace.update(cx, |workspace, cx| {
                if (*db::ALL_FILE_DB_FAILED).load(std::sync::atomic::Ordering::Acquire) {
                    struct DatabaseFailedNotification;

                    workspace.show_notification(
                        NotificationId::unique::<DatabaseFailedNotification>(),
                        cx,
                        |cx| {
                            cx.new(|cx| {
                                MessageNotification::new("Failed to load the database file.", cx)
                                    .primary_message("File an Issue")
                                    .primary_icon(IconName::Plus)
                                    .primary_on_click(|window, cx| {
                                        window.dispatch_action(Box::new(FileBugReport), cx)
                                    })
                            })
                        },
                    );
                }
            });
        })
        .log_err();
}

fn px_with_ui_font_fallback(val: u32, cx: &Context<Workspace>) -> Pixels {
    if val == 0 {
        ThemeSettings::get_global(cx).ui_font_size(cx)
    } else {
        px(val as f32)
    }
}

fn adjust_active_dock_size_by_px(
    px: Pixels,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(active_dock) = workspace
        .all_docks()
        .into_iter()
        .find(|dock| dock.focus_handle(cx).contains_focused(window, cx))
    else {
        return;
    };
    let dock = active_dock.read(cx);
    let Some(panel_size) = workspace.dock_size(&dock, window, cx) else {
        return;
    };
    workspace.resize_dock(dock.position(), panel_size + px, window, cx);
}

fn adjust_open_docks_size_by_px(
    px: Pixels,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let docks = workspace
        .all_docks()
        .into_iter()
        .filter_map(|dock_entity| {
            let dock = dock_entity.read(cx);
            if dock.is_open() {
                let dock_pos = dock.position();
                let panel_size = workspace.dock_size(&dock, window, cx)?;
                Some((dock_pos, panel_size + px))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();

    for (position, new_size) in docks {
        workspace.resize_dock(position, new_size, window, cx);
    }
}

impl Focusable for Workspace {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.active_pane.focus_handle(cx)
    }
}

#[derive(Clone)]
struct DraggedDock(DockPosition);

impl Render for DraggedDock {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

impl Workspace {
    /// The title bar lives in the left dock's header, so once that dock is gone the top-left
    /// pane's tab bar is what sits under the macOS traffic lights and has to make room for them.
    fn sync_traffic_light_pane(
        &mut self,
        centered_layout: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let left_dock_visible = !self.in_scene()
            && self.left_dock.read(cx).is_open()
            && self.zoomed_position != Some(DockPosition::Left);
        let sidebar_on_left = self
            .multi_workspace
            .as_ref()
            .and_then(|multi_workspace| multi_workspace.upgrade())
            .is_some_and(|multi_workspace| {
                let sidebar = multi_workspace.read(cx).sidebar_render_state(cx);
                sidebar.open && sidebar.side == SidebarSide::Left
            });
        let pane = (PlatformStyle::platform() == PlatformStyle::Mac
            && !window.is_fullscreen()
            && !centered_layout
            && !left_dock_visible
            && !sidebar_on_left)
            .then(|| self.center.first_pane());

        let previous = self
            .traffic_light_pane
            .as_ref()
            .and_then(|pane| pane.upgrade());
        if previous == pane {
            return;
        }
        if let Some(previous) = previous {
            previous.update(cx, |pane, cx| pane.set_reserve_traffic_lights(false, cx));
        }
        if let Some(pane) = &pane {
            pane.update(cx, |pane, cx| pane.set_reserve_traffic_lights(true, cx));
        }
        self.traffic_light_pane = pane.as_ref().map(|pane| pane.downgrade());
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        static FIRST_PAINT: AtomicBool = AtomicBool::new(true);
        if FIRST_PAINT.swap(false, std::sync::atomic::Ordering::Relaxed) {
            log::info!("Rendered first frame");
        }

        let pad_center_pane = self.centered_layout
            && self.center.panes().len() == 1
            && self.active_item(cx).is_some();
        let pad_zoomed_pane =
            self.centered_layout && self.zoomed.is_some() && self.zoomed_position.is_none();
        let bottom_dock_zoomed_inline = self.bottom_dock_zoomed_inline(cx);
        self.sync_traffic_light_pane(pad_center_pane, window, cx);
        let render_padding = |size| {
            (size > 0.0).then(|| {
                div()
                    .h_full()
                    .w(relative(size))
                    .bg(cx.theme().colors().editor_background)
                    .border_color(cx.theme().colors().pane_group_border)
            })
        };
        let render_centered_paddings = |enabled: bool| {
            if !enabled {
                return (None, None);
            }

            let settings = WorkspaceSettings::get_global(cx).centered_layout;
            (
                render_padding(Self::adjust_padding(
                    settings.left_padding.map(|padding| padding.0),
                )),
                render_padding(Self::adjust_padding(
                    settings.right_padding.map(|padding| padding.0),
                )),
            )
        };
        let centered_paddings = render_centered_paddings(pad_center_pane);
        let zoomed_paddings = render_centered_paddings(pad_zoomed_pane);
        let ui_font = theme_settings::setup_ui_font(window, cx);
        let card_half_gap = pane_group::workspace_card_gap(cx) / 2.;

        let theme = cx.theme().clone();
        let colors = theme.colors();
        let notification_entities = self
            .notifications
            .iter()
            .map(|(_, notification)| notification.entity_id())
            .collect::<Vec<_>>();
        let pane_render_context = PaneRenderContext {
            follower_states: &self.follower_states,
            active_call: self.active_call(),
            active_pane: &self.active_pane,
            app_state: &self.app_state,
            project: &self.project,
            workspace: &self.weak_self,
        };

        // Covers the islands but not the status bar, whose buttons have to keep working
        // while a panel is zoomed.
        let zoom_overlay =
            self.zoomed.as_ref().and_then(|view| {
                if bottom_dock_zoomed_inline {
                    return None;
                }
                let zoomed_view = view.upgrade()?;
                let zoomed_element =
                    match zoomed_paddings {
                        (None, None) => zoomed_view.into_any_element(),
                        (left, right) => h_flex()
                            .size_full()
                            .when_some(left, |this, padding| {
                                this.child(padding.border_r_1().debug_selector(|| {
                                    "zoomed_centered_layout_left_padding".into()
                                }))
                            })
                            .child(
                                div()
                                    .size_full()
                                    .debug_selector(|| "zoomed_centered_layout_content".into())
                                    .child(zoomed_view),
                            )
                            .when_some(right, |this, padding| {
                                this.child(padding.border_l_1().debug_selector(|| {
                                    "zoomed_centered_layout_right_padding".into()
                                }))
                            })
                            .into_any_element(),
                    };
                let overlay = div()
                    .occlude()
                    .absolute()
                    .overflow_hidden()
                    .border_color(colors.border)
                    .bg(colors.background)
                    .child(zoomed_element)
                    .inset_0()
                    .shadow_lg();

                if !WorkspaceSettings::get_global(cx).zoomed_padding {
                    return Some(overlay);
                }

                Some(match self.zoomed_position {
                    Some(DockPosition::Left) => overlay.right_2().border_r_1(),
                    Some(DockPosition::Devices) | Some(DockPosition::Right) => {
                        overlay.left_2().border_l_1()
                    }
                    Some(DockPosition::Bottom) => overlay.top_2().border_t_1(),
                    None => overlay.top_2().bottom_2().left_2().right_2().border_1(),
                })
            });

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .font(ui_font)
            .gap_0()
            .justify_start()
            .items_start()
            .text_color(colors.text)
            .overflow_hidden()
            .children(self.window_tabs_item.clone())
            .on_modifiers_changed(move |_, _, cx| {
                for &id in &notification_entities {
                    cx.notify(id);
                }
            })
            .child(
                div()
                    .size_full()
                    .relative()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("workspace")
                            .bg(colors.background)
                            .relative()
                            .flex_1()
                            .w_full()
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child({
                                let this = cx.entity();
                                canvas(
                                    move |bounds, window, cx| {
                                        this.update(cx, |this, cx| {
                                            let bounds_changed = this.bounds != bounds;
                                            this.bounds = bounds;

                                            if bounds_changed {
                                                this.left_dock.update(cx, |dock, cx| {
                                                    dock.clamp_panel_size(
                                                        bounds.size.width,
                                                        window,
                                                        cx,
                                                    )
                                                });

                                                this.devices_dock.update(cx, |dock, cx| {
                                                    dock.clamp_panel_size(
                                                        bounds.size.width,
                                                        window,
                                                        cx,
                                                    )
                                                });

                                                this.right_dock.update(cx, |dock, cx| {
                                                    dock.clamp_panel_size(
                                                        bounds.size.width,
                                                        window,
                                                        cx,
                                                    )
                                                });

                                                this.bottom_dock.update(cx, |dock, cx| {
                                                    dock.clamp_panel_size(
                                                        bounds.size.height,
                                                        window,
                                                        cx,
                                                    )
                                                });
                                            }
                                        })
                                    },
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .size_full()
                            })
                            .when(self.zoomed.is_none(), |this| {
                                this.on_drag_move(cx.listener(
                                    move |workspace, e: &DragMoveEvent<DraggedDock>, window, cx| {
                                        if workspace.previous_dock_drag_coordinates
                                            != Some(e.event.position)
                                        {
                                            workspace.previous_dock_drag_coordinates =
                                                Some(e.event.position);

                                            match e.drag(cx).0 {
                                                DockPosition::Left => {
                                                    workspace.resize_left_dock(
                                                        e.event.position.x
                                                            - workspace.bounds.left(),
                                                        window,
                                                        cx,
                                                    );
                                                }
                                                DockPosition::Devices => {
                                                    let right_dock_width = workspace.dock_width(
                                                        &workspace.right_dock,
                                                        window,
                                                        cx,
                                                    );
                                                    workspace.resize_devices_dock(
                                                        workspace.bounds.right()
                                                            - right_dock_width
                                                            - e.event.position.x,
                                                        window,
                                                        cx,
                                                    );
                                                }
                                                DockPosition::Right => {
                                                    workspace.resize_right_dock(
                                                        workspace.bounds.right()
                                                            - e.event.position.x,
                                                        window,
                                                        cx,
                                                    );
                                                }
                                                DockPosition::Bottom => {
                                                    workspace.resize_bottom_dock(
                                                        workspace.bounds.bottom()
                                                            - e.event.position.y,
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            };
                                            workspace.serialize_workspace(window, cx);
                                        }
                                    },
                                ))
                            })
                            .child(if let Some(central_view) = self.visible_central_view() {
                                div()
                                    .flex()
                                    .size_full()
                                    .min_w_0()
                                    .min_h_0()
                                    .child(central_view)
                            } else if self.in_scene() {
                                // Every panel is a tab in `center`, so the docks are not
                                // rendered at all and the pane tree owns the whole area.
                                div()
                                    .flex()
                                    .flex_col()
                                    .size_full()
                                    .min_w_0()
                                    .min_h_0()
                                    .child(
                                        h_flex()
                                            .relative()
                                            .flex_1()
                                            .min_h_0()
                                            .overflow_hidden()
                                            .child(self.render_center(
                                                &pane_render_context,
                                                window,
                                                cx,
                                            ))
                                            .children(zoom_overlay),
                                    )
                                    .when(self.status_bar_visible(cx), |this| {
                                        this.child(
                                            div().m(card_half_gap).child(self.status_bar.clone()),
                                        )
                                    })
                            } else {
                                // The status bar is a card of its own spanning the whole
                                // window below every island, not a strip of the center column.
                                div()
                                    .flex()
                                    .flex_col()
                                    .size_full()
                                    .min_w_0()
                                    .min_h_0()
                                    .child(
                                        div()
                                            .relative()
                                            .flex()
                                            .flex_row()
                                            .flex_1()
                                            .min_h_0()
                                            .children(self.render_dock(
                                                DockPosition::Left,
                                                &self.left_dock,
                                                window,
                                                cx,
                                            ))
                                            .child(
                                                div()
                                                    .relative()
                                                    .flex()
                                                    .flex_col()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .min_h_0()
                                                    .child(
                                                        h_flex()
                                                            .flex_1()
                                                            .min_h_0()
                                                            .overflow_hidden()
                                                            .when_some(
                                                                centered_paddings.0,
                                                                |this, padding| {
                                                                    this.child(padding.border_r_1())
                                                                },
                                                            )
                                                            .child(self.render_center(
                                                                &pane_render_context,
                                                                window,
                                                                cx,
                                                            ))
                                                            .when_some(
                                                                centered_paddings.1,
                                                                |this, padding| {
                                                                    this.child(padding.border_l_1())
                                                                },
                                                            ),
                                                    )
                                                    .children(self.render_dock(
                                                        DockPosition::Bottom,
                                                        &self.bottom_dock,
                                                        window,
                                                        cx,
                                                    )),
                                            )
                                            .children(self.render_dock(
                                                DockPosition::Devices,
                                                &self.devices_dock,
                                                window,
                                                cx,
                                            ))
                                            .children(self.render_dock(
                                                DockPosition::Right,
                                                &self.right_dock,
                                                window,
                                                cx,
                                            ))
                                            .children(zoom_overlay),
                                    )
                                    .when(self.status_bar_visible(cx), |this| {
                                        this.child(
                                            div().m(card_half_gap).child(self.status_bar.clone()),
                                        )
                                    })
                            })
                            .children(self.render_notifications(window, cx)),
                    )
                    .child(self.toast_layer.clone()),
            )
    }
}

impl WorkspaceStore {
    pub fn new(client: Arc<Client>, cx: &mut Context<Self>) -> Self {
        Self {
            workspaces: Default::default(),
            _subscriptions: vec![
                client.add_request_handler(cx.weak_entity(), Self::handle_follow),
                client.add_message_handler(cx.weak_entity(), Self::handle_update_followers),
            ],
            client,
        }
    }

    pub fn update_followers(
        &self,
        project_id: Option<u64>,
        update: proto::update_followers::Variant,
        cx: &App,
    ) -> Option<()> {
        let active_call = GlobalAnyActiveCall::try_global(cx)?;
        let room_id = active_call.0.room_id(cx)?;
        self.client
            .send(proto::UpdateFollowers {
                room_id,
                project_id,
                variant: Some(update),
            })
            .log_err()
    }

    pub async fn handle_follow(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::Follow>,
        mut cx: AsyncApp,
    ) -> Result<proto::FollowResponse> {
        this.update(&mut cx, |this, cx| {
            let follower = Follower {
                project_id: envelope.payload.project_id,
                peer_id: envelope.original_sender_id()?,
            };

            let mut response = proto::FollowResponse::default();

            this.workspaces.retain(|(window_handle, weak_workspace)| {
                let Some(workspace) = weak_workspace.upgrade() else {
                    return false;
                };
                window_handle
                    .update(cx, |_, window, cx| {
                        workspace.update(cx, |workspace, cx| {
                            let handler_response =
                                workspace.handle_follow(follower.project_id, window, cx);
                            if let Some(active_view) = handler_response.active_view
                                && workspace.project.read(cx).remote_id() == follower.project_id
                            {
                                response.active_view = Some(active_view)
                            }
                        });
                    })
                    .is_ok()
            });

            Ok(response)
        })
    }

    async fn handle_update_followers(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::UpdateFollowers>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        let leader_id = envelope.original_sender_id()?;
        let update = envelope.payload;

        this.update(&mut cx, |this, cx| {
            this.workspaces.retain(|(window_handle, weak_workspace)| {
                let Some(workspace) = weak_workspace.upgrade() else {
                    return false;
                };
                window_handle
                    .update(cx, |_, window, cx| {
                        workspace.update(cx, |workspace, cx| {
                            let project_id = workspace.project.read(cx).remote_id();
                            if update.project_id != project_id && update.project_id.is_some() {
                                return;
                            }
                            workspace.handle_update_followers(
                                leader_id,
                                update.clone(),
                                window,
                                cx,
                            );
                        });
                    })
                    .is_ok()
            });
            Ok(())
        })
    }

    pub fn workspaces(&self) -> impl Iterator<Item = &WeakEntity<Workspace>> {
        self.workspaces.iter().map(|(_, weak)| weak)
    }

    pub fn workspaces_with_windows(
        &self,
    ) -> impl Iterator<Item = (gpui::AnyWindowHandle, &WeakEntity<Workspace>)> {
        self.workspaces.iter().map(|(window, weak)| (*window, weak))
    }
}

impl ViewId {
    pub(crate) fn from_proto(message: proto::ViewId) -> Result<Self> {
        Ok(Self {
            creator: message
                .creator
                .map(CollaboratorId::PeerId)
                .context("creator is missing")?,
            id: message.id,
        })
    }

    pub(crate) fn to_proto(self) -> Option<proto::ViewId> {
        if let CollaboratorId::PeerId(peer_id) = self.creator {
            Some(proto::ViewId {
                creator: Some(peer_id),
                id: self.id,
            })
        } else {
            None
        }
    }
}

impl FollowerState {
    fn pane(&self) -> &Entity<Pane> {
        self.dock_pane.as_ref().unwrap_or(&self.center_pane)
    }
}

pub trait WorkspaceHandle {
    fn file_project_paths(&self, cx: &App) -> Vec<ProjectPath>;
}

impl WorkspaceHandle for Entity<Workspace> {
    fn file_project_paths(&self, cx: &App) -> Vec<ProjectPath> {
        self.read(cx)
            .worktrees(cx)
            .flat_map(|worktree| {
                let worktree_id = worktree.read(cx).id();
                worktree.read(cx).files(true, 0).map(move |f| ProjectPath {
                    worktree_id,
                    path: f.path.clone(),
                })
            })
            .collect::<Vec<_>>()
    }
}

pub async fn last_opened_workspace_location(
    db: &WorkspaceDb,
    fs: &dyn fs::Fs,
) -> Option<(WorkspaceId, SerializedWorkspaceLocation, PathList)> {
    db.last_workspace(fs)
        .await
        .log_err()
        .flatten()
        .map(|workspace| (workspace.workspace_id, workspace.location, workspace.paths))
}

pub async fn last_session_workspace_locations(
    db: &WorkspaceDb,
    last_session_id: &str,
    last_session_window_stack: Option<Vec<WindowId>>,
    fs: &dyn fs::Fs,
) -> Option<Vec<SessionWorkspace>> {
    db.last_session_workspace_locations(last_session_id, last_session_window_stack, fs)
        .await
        .log_err()
}

pub async fn restore_multiworkspace(
    multi_workspace: SerializedMultiWorkspace,
    app_state: Arc<AppState>,
    cx: &mut AsyncApp,
) -> anyhow::Result<WindowHandle<MultiWorkspace>> {
    let SerializedMultiWorkspace {
        active_workspace,
        state,
    } = multi_workspace;

    let workspace_result = cx
        .update(|cx| open_saved_workspace(&active_workspace, app_state.clone(), false, cx))
        .await;

    let window_handle = match workspace_result {
        Ok(handle) => {
            restore_native_window_state(handle, active_workspace.workspace_id, cx);
            handle
                .update(cx, |_, window, _cx| {
                    window.activate_window();
                })
                .ok();
            handle
        }
        Err(err) => {
            log::error!("Failed to restore active workspace: {err:#}");

            let mut fallback_handle = None;
            for key in &state.project_groups {
                let key: ProjectGroupKey = key.clone().into();
                let paths = key.path_list().paths().to_vec();
                match cx
                    .update(|cx| {
                        Workspace::new_local(
                            paths,
                            app_state.clone(),
                            None,
                            None,
                            None,
                            OpenMode::Activate,
                            cx,
                        )
                    })
                    .await
                {
                    Ok(OpenResult { window, .. }) => {
                        fallback_handle = Some(window);
                        break;
                    }
                    Err(fallback_err) => {
                        log::error!("Fallback project group also failed: {fallback_err:#}");
                    }
                }
            }

            fallback_handle.ok_or(err)?
        }
    };

    apply_restored_multiworkspace_state(window_handle, &state, app_state.fs.clone(), cx).await;

    window_handle
        .update(cx, |_, window, _cx| {
            window.activate_window();
        })
        .ok();

    Ok(window_handle)
}

pub fn open_saved_workspace(
    saved: &SessionWorkspace,
    app_state: Arc<AppState>,
    keeps_saved_state_while_restoring: bool,
    cx: &mut App,
) -> impl Future<Output = anyhow::Result<WindowHandle<MultiWorkspace>>> + use<> {
    if saved.paths.is_empty() {
        open_workspace_by_id(
            saved.workspace_id,
            app_state,
            None,
            keeps_saved_state_while_restoring,
            cx,
        )
        .left_future()
    } else {
        let init = keeps_saved_state_while_restoring.then(|| {
            Box::new(
                |workspace: &mut Workspace, _: &mut Window, _: &mut Context<Workspace>| {
                    workspace.keeps_saved_state_while_restoring = true;
                },
            )
                as Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + Send>
        });
        Workspace::new_local(
            saved.paths.paths().to_vec(),
            app_state,
            None,
            None,
            init,
            OpenMode::Add,
            cx,
        )
        .map(|result| result.map(|result| result.window))
        .right_future()
    }
}

pub async fn apply_restored_multiworkspace_state(
    window_handle: WindowHandle<MultiWorkspace>,
    state: &MultiWorkspaceState,
    fs: Arc<dyn fs::Fs>,
    cx: &mut AsyncApp,
) {
    let MultiWorkspaceState {
        sidebar_open,
        project_groups,
        sidebar_state,
        ..
    } = state;

    if !project_groups.is_empty() {
        // Resolve linked worktree paths to their main repo paths so
        // stale keys from previous sessions get normalized and deduped.
        let mut resolved_groups: Vec<SerializedProjectGroupState> = Vec::new();
        for serialized in project_groups.iter().cloned() {
            let SerializedProjectGroupState { key, expanded } = serialized.into_restored_state();
            if key.path_list().paths().is_empty() {
                continue;
            }
            let mut resolved_paths = Vec::new();
            for path in key.path_list().paths() {
                if key.host().is_none()
                    && let Some(common_dir) =
                        project::discover_root_repo_common_dir(path, fs.as_ref()).await
                    && !project::is_submodule_git_dir(&common_dir)
                {
                    let main_path = project::repo_identity_path(&common_dir, PathStyle::local());
                    resolved_paths.push(main_path.to_path_buf());
                } else {
                    resolved_paths.push(path.to_path_buf());
                }
            }
            let resolved =
                ProjectGroupKey::new(key.host().cloned(), PathList::new(&resolved_paths));
            if !resolved_groups.iter().any(|g| g.key == resolved) {
                resolved_groups.push(SerializedProjectGroupState {
                    key: resolved,
                    expanded,
                });
            }
        }

        window_handle
            .update(cx, |multi_workspace, _window, cx| {
                multi_workspace.restore_project_groups(resolved_groups, cx);
            })
            .ok();
    }

    if *sidebar_open {
        window_handle
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.restore_open_sidebar(cx);
            })
            .ok();
    }

    if let Some(sidebar_state) = sidebar_state {
        window_handle
            .update(cx, |multi_workspace, window, cx| {
                if let Some(sidebar) = multi_workspace.sidebar() {
                    sidebar.restore_serialized_state(sidebar_state, window, cx);
                }
                multi_workspace.serialize(cx);
            })
            .ok();
    }
}

pub fn restore_native_window_state(
    window_handle: WindowHandle<MultiWorkspace>,
    workspace_id: WorkspaceId,
    cx: &mut AsyncApp,
) {
    if window_bounds_env_override().is_some() {
        return;
    }
    let Some((Some(display), Some(native_window_state))) = cx
        .update(|cx| WorkspaceDb::global(cx))
        .native_window_state(workspace_id)
        .log_err()
        .flatten()
    else {
        return;
    };
    let display_connected = cx.update(|cx| {
        cx.displays()
            .into_iter()
            .any(|connected_display| connected_display.uuid().ok() == Some(display))
    });
    if !display_connected {
        return;
    }
    window_handle
        .update(cx, |_, window, _cx| {
            window.restore_native_window_state(&native_window_state);
        })
        .log_err();
}

actions!(
    collab,
    [
        /// Opens the channel notes for the current call.
        ///
        /// Use `collab_panel::OpenSelectedChannelNotes` to open the channel notes for the selected
        /// channel in the collab panel.
        ///
        /// If you want to open a specific channel, use `zed::OpenZedUrl` with a channel notes URL -
        /// can be copied via "Copy link to section" in the context menu of the channel notes
        /// buffer. These URLs look like `https://zed.dev/channel/channel-name-CHANNEL_ID/notes`.
        OpenChannelNotes,
        /// Mutes your microphone.
        Mute,
        /// Deafens yourself (mute both microphone and speakers).
        Deafen,
        /// Leaves the current call.
        LeaveCall,
        /// Shares the current project with collaborators.
        ShareProject,
        /// Shares your screen with collaborators.
        ScreenShare,
        /// Copies the current room name and session id for debugging purposes.
        CopyRoomId,
    ]
);

/// Opens the channel notes for a specific channel by its ID.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = collab)]
#[serde(deny_unknown_fields)]
pub struct OpenChannelNotesById {
    pub channel_id: u64,
}

actions!(
    zed,
    [
        /// Opens the Zed log file.
        OpenLog,
        /// Reveals the Zed log file in the system file manager.
        RevealLogInFileManager
    ]
);

async fn join_channel_internal(
    channel_id: ChannelId,
    app_state: &Arc<AppState>,
    requesting_window: Option<WindowHandle<MultiWorkspace>>,
    requesting_workspace: Option<WeakEntity<Workspace>>,
    active_call: &dyn AnyActiveCall,
    cx: &mut AsyncApp,
) -> Result<bool> {
    let (should_prompt, already_in_channel) = cx.update(|cx| {
        if !active_call.is_in_room(cx) {
            return (false, false);
        }

        let already_in_channel = active_call.channel_id(cx) == Some(channel_id);
        let should_prompt = active_call.is_sharing_project(cx)
            && active_call.has_remote_participants(cx)
            && !already_in_channel;
        (should_prompt, already_in_channel)
    });

    if already_in_channel {
        let task = cx.update(|cx| {
            if let Some((project, host)) = active_call.most_active_project(cx) {
                Some(join_in_room_project(project, host, app_state.clone(), cx))
            } else {
                None
            }
        });
        if let Some(task) = task {
            task.await?;
        }
        return anyhow::Ok(true);
    }

    if should_prompt {
        if let Some(multi_workspace) = requesting_window {
            let answer = multi_workspace
                .update(cx, |_, window, cx| {
                    window.prompt(
                        PromptLevel::Warning,
                        "Do you want to switch channels?",
                        Some("Leaving this call will unshare your current project."),
                        &["Yes, Join Channel", "Cancel"],
                        cx,
                    )
                })?
                .await;

            if answer == Ok(1) {
                return Ok(false);
            }
        } else {
            return Ok(false);
        }
    }

    let client = cx.update(|cx| active_call.client(cx));

    let mut client_status = client.status();

    // this loop will terminate within client::CONNECTION_TIMEOUT seconds.
    'outer: loop {
        let Some(status) = client_status.recv().await else {
            anyhow::bail!("error connecting");
        };

        match status {
            Status::Connecting
            | Status::Authenticating
            | Status::Authenticated
            | Status::Reconnecting
            | Status::Reauthenticating
            | Status::Reauthenticated => continue,
            Status::Connected { .. } => break 'outer,
            Status::SignedOut | Status::AuthenticationError => {
                return Err(ErrorCode::SignedOut.into());
            }
            Status::UpgradeRequired => return Err(ErrorCode::UpgradeRequired.into()),
            Status::ConnectionError | Status::ConnectionLost | Status::ReconnectionError { .. } => {
                return Err(ErrorCode::Disconnected.into());
            }
        }
    }

    let joined = cx
        .update(|cx| active_call.join_channel(channel_id, cx))
        .await?;

    if !joined {
        return anyhow::Ok(true);
    }

    cx.update(|cx| active_call.room_update_completed(cx)).await;

    let task = cx.update(|cx| {
        if let Some((project, host)) = active_call.most_active_project(cx) {
            return Some(join_in_room_project(project, host, app_state.clone(), cx));
        }

        // If you are the first to join a channel, see if you should share your project.
        if !active_call.has_remote_participants(cx)
            && !active_call.local_participant_is_guest(cx)
            && let Some(workspace) = requesting_workspace.as_ref().and_then(|w| w.upgrade())
        {
            let project = workspace.update(cx, |workspace, cx| {
                let project = workspace.project.read(cx);

                if !active_call.share_on_join(cx) {
                    return None;
                }

                if (project.is_local() || project.is_via_remote_server())
                    && project.visible_worktrees(cx).any(|tree| {
                        tree.read(cx)
                            .root_entry()
                            .is_some_and(|entry| entry.is_dir())
                    })
                {
                    Some(workspace.project.clone())
                } else {
                    None
                }
            });
            if let Some(project) = project {
                let share_task = active_call.share_project(project, cx);
                return Some(cx.spawn(async move |_cx| -> Result<()> {
                    share_task.await?;
                    Ok(())
                }));
            }
        }

        None
    });
    if let Some(task) = task {
        task.await?;
        return anyhow::Ok(true);
    }
    anyhow::Ok(false)
}

fn serialize_pane_handle(
    pane_handle: &Entity<Pane>,
    window: &mut Window,
    cx: &mut App,
) -> SerializedPane {
    let (items, active, pinned_count) = {
        let pane = pane_handle.read(cx);
        let active_item_id = pane.active_item().map(|item| item.item_id());
        // Pinned tabs are the leading tabs of a pane, so the pinned count has to
        // shrink along with every pinned item that is dropped here. Otherwise a
        // tab that was not pinned would take the dropped item's slot and come
        // back pinned on the next restore.
        let pinned_region = 0..pane.pinned_count();
        let mut pinned_count = pane.pinned_count();
        let items = pane
            .items()
            .enumerate()
            .filter_map(|(index, handle)| {
                let Some(handle) = handle.to_serializable_item_handle(cx) else {
                    if pinned_region.contains(&index) {
                        pinned_count -= 1;
                    }
                    return None;
                };

                Some(SerializedItem {
                    kind: Arc::from(handle.serialized_item_kind()),
                    item_id: handle.item_id().as_u64(),
                    active: Some(handle.item_id()) == active_item_id,
                    preview: pane.is_active_preview_item(handle.item_id()),
                })
            })
            .collect::<Vec<_>>();

        (items, pane.has_focus(window, cx), pinned_count)
    };

    let accepts_kinds = pane_handle
        .read(cx)
        .accepts_kinds()
        .iter()
        .map(|kind| kind.as_str().to_owned())
        .collect();
    SerializedPane::with_kinds(items, active, pinned_count, accepts_kinds)
}

pub fn join_channel(
    channel_id: ChannelId,
    app_state: Arc<AppState>,
    requesting_window: Option<WindowHandle<MultiWorkspace>>,
    requesting_workspace: Option<WeakEntity<Workspace>>,
    cx: &mut App,
) -> Task<Result<()>> {
    let active_call = GlobalAnyActiveCall::global(cx).clone();
    cx.spawn(async move |cx| {
        let result = join_channel_internal(
            channel_id,
            &app_state,
            requesting_window,
            requesting_workspace,
            &*active_call.0,
            cx,
        )
        .await;

        // join channel succeeded, and opened a window
        if matches!(result, Ok(true)) {
            return anyhow::Ok(());
        }

        // find an existing workspace to focus and show call controls
        let mut active_window = requesting_window.or_else(|| activate_any_workspace_window(cx));
        if active_window.is_none() {
            // no open workspaces, make one to show the error in (blergh)
            let OpenResult {
                window: window_handle,
                ..
            } = cx
                .update(|cx| {
                    Workspace::new_local(
                        vec![],
                        app_state.clone(),
                        requesting_window,
                        None,
                        None,
                        OpenMode::Activate,
                        cx,
                    )
                })
                .await?;

            window_handle
                .update(cx, |_, window, _cx| {
                    window.activate_window();
                })
                .ok();

            if result.is_ok() {
                cx.update(|cx| {
                    cx.dispatch_action(&OpenChannelNotes);
                });
            }

            active_window = Some(window_handle);
        }

        if let Err(err) = result {
            log::error!("failed to join channel: {}", err);
            if let Some(active_window) = active_window {
                active_window
                    .update(cx, |_, window, cx| {
                        let detail: SharedString = match err.error_code() {
                            ErrorCode::SignedOut => "Please sign in to continue.".into(),
                            ErrorCode::UpgradeRequired => concat!(
                                "You are running an unsupported version of Asylum. ",
                                "Please update to continue."
                            )
                            .into(),
                            ErrorCode::NoSuchChannel => concat!(
                                "No matching channel was found. ",
                                "Please check the link and try again."
                            )
                            .into(),
                            ErrorCode::Forbidden => concat!(
                                "This channel is private, and you do not have access. ",
                                "Please ask someone to add you and try again."
                            )
                            .into(),
                            ErrorCode::Disconnected => {
                                "Please check your internet connection and try again.".into()
                            }
                            _ => format!("{}\n\nPlease try again.", err).into(),
                        };
                        window.prompt(
                            PromptLevel::Critical,
                            "Failed to join channel",
                            Some(&detail),
                            &["OK"],
                            cx,
                        )
                    })?
                    .await
                    .ok();
            }
        }

        // return ok, we showed the error to the user.
        anyhow::Ok(())
    })
}

pub async fn get_any_active_multi_workspace(
    app_state: Arc<AppState>,
    mut cx: AsyncApp,
) -> anyhow::Result<WindowHandle<MultiWorkspace>> {
    // find an existing workspace to focus and show call controls
    let active_window = activate_any_workspace_window(&mut cx);
    if active_window.is_none() {
        cx.update(|cx| {
            Workspace::new_local(
                vec![],
                app_state.clone(),
                None,
                None,
                None,
                OpenMode::Activate,
                cx,
            )
        })
        .await?;
    }
    activate_any_workspace_window(&mut cx).context("could not open zed")
}

pub fn activate_any_workspace_window(cx: &mut AsyncApp) -> Option<WindowHandle<MultiWorkspace>> {
    cx.update(|cx| {
        if let Some(workspace_window) = cx
            .active_window()
            .and_then(|window| window.downcast::<MultiWorkspace>())
        {
            return Some(workspace_window);
        }

        for window in cx.windows() {
            if let Some(workspace_window) = window.downcast::<MultiWorkspace>() {
                workspace_window
                    .update(cx, |_, window, _| window.activate_window())
                    .ok();
                return Some(workspace_window);
            }
        }
        None
    })
}

pub struct WorkspaceOpenTarget {
    pub window: WindowHandle<MultiWorkspace>,
    pub workspace: Entity<Workspace>,
    pub visible: OpenVisible,
}

fn matches_remote_location(
    connection: &RemoteConnectionOptions,
    requested: &RemoteConnectionOptions,
) -> bool {
    match (connection, requested) {
        (RemoteConnectionOptions::Ssh(_), RemoteConnectionOptions::Ssh(_)) => {
            connection.identity() == requested.identity()
        }
        (RemoteConnectionOptions::Wsl(connection), RemoteConnectionOptions::Wsl(requested)) => {
            // The WSL username is not consistently populated in the workspace location, so ignore it for now.
            connection.distro_name == requested.distro_name
        }
        (
            RemoteConnectionOptions::Docker(connection),
            RemoteConnectionOptions::Docker(requested),
        ) => connection.container_id == requested.container_id,
        #[cfg(any(test, feature = "test-support"))]
        (RemoteConnectionOptions::Mock(connection), RemoteConnectionOptions::Mock(requested)) => {
            connection.id == requested.id
        }
        _ => false,
    }
}

fn matches_requested_host(project: &Project, requested: &ProjectHost<'_>, cx: &App) -> bool {
    match requested {
        ProjectHost::Local => project.is_local(),
        ProjectHost::Remote(requested) => {
            let Some(connection) = project.remote_connection_options(cx) else {
                return false;
            };

            if !matches_remote_location(connection, requested) {
                return false;
            }

            match (connection, *requested) {
                (
                    RemoteConnectionOptions::Ssh(options),
                    RemoteConnectionOptions::Ssh(requested_options),
                ) => {
                    // SSH arguments can override the host and user.
                    // Normalize the args to make None == Some(vec![]) for comparison.
                    options.args.as_deref().unwrap_or_default()
                        == requested_options.args.as_deref().unwrap_or_default()
                }
                (
                    RemoteConnectionOptions::Docker(options),
                    RemoteConnectionOptions::Docker(requested_options),
                ) => options.remote_user == requested_options.remote_user,
                _ => true,
            }
        }
    }
}

pub fn workspace_windows_for_location<'a>(
    serialized_location: &'a SerializedWorkspaceLocation,
    cx: &'a App,
) -> impl Iterator<Item = WindowHandle<MultiWorkspace>> + 'a {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .filter(move |multi_workspace| {
            multi_workspace.read(cx).is_ok_and(|multi_workspace| {
                multi_workspace.workspaces().any(|workspace| {
                    let project = workspace.read(cx).project.read(cx);

                    match (project.remote_connection_options(cx), serialized_location) {
                        (Some(connection), SerializedWorkspaceLocation::Remote(requested)) => {
                            matches_remote_location(connection, requested)
                        }
                        (None, SerializedWorkspaceLocation::Local) => project.is_local(),
                        _ => false,
                    }
                })
            })
        })
}

fn preferred_workspace_target(
    host: &ProjectHost<'_>,
    visible: OpenVisible,
    cx: &App,
) -> Option<WorkspaceOpenTarget> {
    let target_for_window = |window: WindowHandle<MultiWorkspace>| {
        let multi_workspace = window.read(cx).ok()?;
        let active_workspace = multi_workspace.workspace();
        let matches_host = |workspace: &Entity<Workspace>| {
            matches_requested_host(workspace.read(cx).project.read(cx), host, cx)
        };

        let workspace = if matches_host(active_workspace) {
            active_workspace
        } else {
            multi_workspace
                .workspaces()
                .find(|workspace| *workspace != active_workspace && matches_host(workspace))?
        };

        Some(WorkspaceOpenTarget {
            window,
            workspace: workspace.clone(),
            visible: visible.clone(),
        })
    };

    let active_window = cx
        .active_window()
        .and_then(|window| window.downcast::<MultiWorkspace>());

    if let Some(window) = active_window
        && let Some(target) = target_for_window(window)
    {
        Some(target)
    } else {
        cx.windows()
            .into_iter()
            .filter_map(|window| window.downcast::<MultiWorkspace>())
            .filter(|window| Some(*window) != active_window)
            .find_map(target_for_window)
    }
}

/// `ssh://` URL paths arrive unconverted, because each remote has its own path style. Every
/// candidate converts its own copy, so the caller's paths reach a fresh connection unchanged.
fn paths_for_candidate<'a>(
    abs_paths: &'a [impl AsRef<Path>],
    host: &ProjectHost<'_>,
    path_style: PathStyle,
) -> Vec<&'a Path> {
    abs_paths
        .iter()
        .map(|path| {
            let path = path.as_ref();
            match (host, path.to_str()) {
                (ProjectHost::Remote(_), Some(url_path)) => {
                    Path::new(util::paths::url_path_to_path(url_path, path_style))
                }
                _ => path,
            }
        })
        .collect()
}

pub fn find_existing_workspace(
    abs_paths: &[impl AsRef<Path>],
    open_options: &OpenOptions,
    host: &ProjectHost<'_>,
    cx: &mut AsyncApp,
) -> Option<WorkspaceOpenTarget> {
    cx.update(|cx| {
        let mut existing = None;
        let mut best_match = None;
        let active_window = cx.active_window();

        if open_options.workspace_matching != WorkspaceMatching::None {
            for window in cx
                .windows()
                .into_iter()
                .filter_map(|window| window.downcast::<MultiWorkspace>())
            {
                if let Ok(multi_workspace) = window.read(cx) {
                    let active_workspace = multi_workspace.workspace();
                    for workspace in std::iter::once(active_workspace).chain(
                        multi_workspace
                            .workspaces()
                            .filter(|workspace| *workspace != active_workspace),
                    ) {
                        let workspace_ref = workspace.read(cx);
                        let project = workspace_ref.project.read(cx);

                        if !matches_requested_host(project, host, cx) {
                            continue;
                        }

                        let paths = paths_for_candidate(abs_paths, host, project.path_style(cx));
                        let visibility = match open_options.workspace_matching {
                            WorkspaceMatching::None => None,
                            WorkspaceMatching::MatchExact => {
                                project.visibility_for_paths(&paths, true, cx)
                            }
                            WorkspaceMatching::MatchSubpaths => {
                                project.visibility_for_subpaths(&paths, cx)
                            }
                            WorkspaceMatching::MatchSubdirectory => {
                                project.visibility_for_paths(&paths, false, cx)
                            }
                        };

                        let match_priority = visibility
                            .map(|visible| (visible, Some(window.into()) == active_window));
                        if match_priority > best_match {
                            existing = Some(WorkspaceOpenTarget {
                                window,
                                workspace: workspace.clone(),
                                visible: OpenVisible::All,
                            });
                            best_match = match_priority;
                        }
                    }
                }
            }

            if existing.is_none()
                && open_options.workspace_matching == WorkspaceMatching::MatchSubdirectory
            {
                existing = preferred_workspace_target(host, OpenVisible::All, cx);
            }

            let all_paths_are_files = existing.as_ref().is_some_and(|target| {
                let workspace = target.workspace.read(cx);
                let project = workspace.project.read(cx);
                let path_style = workspace.path_style(cx);
                let paths = paths_for_candidate(abs_paths, host, path_style);

                !paths.iter().any(|path| {
                    let path = util::paths::SanitizedPath::new(path);

                    project
                        .worktrees(cx)
                        .filter_map(|worktree| {
                            let worktree = worktree.read(cx);
                            let abs_path = worktree.abs_path();

                            let relative_path = path_style
                                .strip_prefix(path.as_ref(), abs_path.as_ref())
                                .ok()?;
                            let relative_path = RelPath::new(relative_path, path_style).ok()?;

                            worktree.entry_for_path(&relative_path)
                        })
                        .any(|entry| entry.is_dir())
                })
            });

            if open_options.wait && existing.is_some() && all_paths_are_files {
                existing = preferred_workspace_target(host, OpenVisible::None, cx).or(existing);
            }
        }

        existing
    })
}

/// Controls whether to reuse an existing workspace whose worktrees contain the
/// given paths, and how broadly to match.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum WorkspaceMatching {
    /// Always open a new workspace. No matching against existing worktrees.
    None,
    /// Match paths against existing worktree roots and files within them.
    #[default]
    MatchExact,
    /// Match files and directories inside existing worktrees, excluding the
    /// worktree roots themselves.
    MatchSubpaths,
    /// Match paths against existing worktrees including subdirectories, and
    /// fall back to a workspace on the requested host if none match, preferring
    /// the focused window and its active workspace.
    MatchSubdirectory,
}

#[derive(Clone)]
pub struct OpenOptions {
    pub visible: Option<OpenVisible>,
    pub focus: Option<bool>,
    pub workspace_matching: WorkspaceMatching,
    /// Whether to add unmatched directories to the existing window's sidebar
    /// rather than opening a new window. Defaults to true, matching the default
    /// `cli_default_open_behavior` setting.
    pub add_dirs_to_sidebar: bool,
    pub wait: bool,
    pub requesting_window: Option<WindowHandle<MultiWorkspace>>,
    pub open_mode: OpenMode,
    pub env: Option<HashMap<String, String>>,
    pub open_in_dev_container: bool,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            visible: None,
            focus: None,
            workspace_matching: WorkspaceMatching::default(),
            add_dirs_to_sidebar: true,
            wait: false,
            requesting_window: None,
            open_mode: OpenMode::default(),
            env: None,
            open_in_dev_container: false,
        }
    }
}

impl OpenOptions {
    fn should_reuse_existing_window(&self) -> bool {
        !matches!(
            self.workspace_matching,
            WorkspaceMatching::None | WorkspaceMatching::MatchSubpaths
        ) && self.open_mode != OpenMode::NewWindow
    }
}

/// The result of opening a workspace via [`open_paths`], [`Workspace::new_local`],
/// or [`Workspace::open_workspace_for_paths`].
pub struct OpenResult {
    pub window: WindowHandle<MultiWorkspace>,
    pub workspace: Entity<Workspace>,
    pub opened_items: Vec<Option<anyhow::Result<Box<dyn ItemHandle>>>>,
}

/// Opens a workspace by its database ID, used for restoring empty workspaces with unsaved content.
pub fn open_workspace_by_id(
    workspace_id: WorkspaceId,
    app_state: Arc<AppState>,
    requesting_window: Option<WindowHandle<MultiWorkspace>>,
    keeps_saved_state_while_restoring: bool,
    cx: &mut App,
) -> Task<anyhow::Result<WindowHandle<MultiWorkspace>>> {
    let project_handle = Project::local(
        app_state.client.clone(),
        app_state.node_runtime.clone(),
        app_state.user_store.clone(),
        app_state.languages.clone(),
        app_state.fs.clone(),
        None,
        project::LocalProjectFlags {
            init_worktree_trust: true,
            ..project::LocalProjectFlags::default()
        },
        cx,
    );

    let db = WorkspaceDb::global(cx);
    let kvp = db::kvp::KeyValueStore::global(cx);
    cx.spawn(async move |cx| {
        let serialized_workspace = db
            .workspace_for_id(workspace_id)
            .with_context(|| format!("Workspace {workspace_id:?} not found"))?;

        let centered_layout = serialized_workspace.centered_layout;

        let (window, workspace) = if let Some(window) = requesting_window {
            let workspace = window.update(cx, |multi_workspace, window, cx| {
                let workspace = cx.new(|cx| {
                    let mut workspace = Workspace::new(
                        Some(workspace_id),
                        project_handle.clone(),
                        app_state.clone(),
                        window,
                        cx,
                    );
                    workspace.centered_layout = centered_layout;
                    workspace
                });
                multi_workspace.add(workspace.clone(), &*window, cx);
                workspace
            })?;
            (window, workspace)
        } else {
            let window_bounds_override = window_bounds_env_override();

            let (window_bounds, display) = if let Some(bounds) = window_bounds_override {
                (Some(WindowBounds::Windowed(bounds)), None)
            } else if let Some(display) = serialized_workspace.display
                && let Some(bounds) = serialized_workspace.window_bounds.as_ref()
            {
                (Some(bounds.0), Some(display))
            } else if let Some((display, bounds)) = persistence::read_default_window_bounds(&kvp) {
                (Some(bounds), Some(display))
            } else {
                (None, None)
            };

            let options = cx.update(|cx| {
                let mut options = (app_state.build_window_options)(display, cx);
                options.window_bounds = window_bounds;
                options
            });

            let window = cx.open_window(options, {
                let app_state = app_state.clone();
                let project_handle = project_handle.clone();
                move |window, cx| {
                    let workspace = cx.new(|cx| {
                        let mut workspace = Workspace::new(
                            Some(workspace_id),
                            project_handle,
                            app_state,
                            window,
                            cx,
                        );
                        workspace.centered_layout = centered_layout;
                        workspace
                    });
                    cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
                }
            })?;

            let workspace = window.update(cx, |multi_workspace: &mut MultiWorkspace, _, _cx| {
                multi_workspace.workspace().clone()
            })?;

            (window, workspace)
        };

        notify_if_database_failed(window, cx);

        // Restore items from the serialized workspace
        window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.keeps_saved_state_while_restoring = keeps_saved_state_while_restoring;
                    open_items(
                        workspace,
                        Some(serialized_workspace),
                        Vec::new(),
                        window,
                        cx,
                    )
                })
            })?
            .await?;

        window.update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.serialize_workspace(window, cx);
            });
        })?;

        Ok(window)
    })
}

pub fn open_paths(
    abs_paths: &[PathBuf],
    app_state: Arc<AppState>,
    open_options: OpenOptions,
    cx: &mut App,
) -> Task<anyhow::Result<OpenResult>> {
    let abs_paths = abs_paths.to_vec();

    cx.spawn(async move |cx| {
        let mut reuse_target =
            find_existing_workspace(&abs_paths, &open_options, &ProjectHost::Local, cx);

        let mut creation_window = open_options.requesting_window;

        // Fallback: if no workspace contains the paths and all paths are files,
        // prefer an existing local workspace window (active window first).
        if open_options.should_reuse_existing_window() && reuse_target.is_none() {
            let all_paths = abs_paths.iter().map(|path| app_state.fs.metadata(path));
            let all_metadatas = futures::future::join_all(all_paths)
                .await
                .into_iter()
                .filter_map(|result| result.ok().flatten());

            if all_metadatas.into_iter().all(|file| !file.is_dir) {
                reuse_target = cx
                    .update(|cx| {
                        preferred_workspace_target(&ProjectHost::Local, OpenVisible::None, cx)
                    })
                    .or(reuse_target);
            }
        }

        // Fallback for directories: when no flag is specified and no existing
        // workspace matched, check the user's setting to decide whether to add
        // the directory as a new workspace in the active window's MultiWorkspace
        // or open a new window.
        // Skip when requesting_window is already set: the caller (e.g.
        // open_workspace_for_paths reusing an empty window) already chose the
        // target window, so we must not open the sidebar as a side-effect.
        if open_options.should_reuse_existing_window()
            && reuse_target.is_none()
            && creation_window.is_none()
        {
            let use_existing_window = open_options.add_dirs_to_sidebar;

            if use_existing_window {
                creation_window = cx.update(|cx| {
                    let active_window = cx
                        .active_window()
                        .and_then(|window| window.downcast::<MultiWorkspace>());

                    workspace_windows_for_location(&SerializedWorkspaceLocation::Local, cx)
                        .min_by_key(|window| Some(*window) != active_window)
                        .filter(|window| {
                            window
                                .read(cx)
                                .is_ok_and(|mw| mw.multi_workspace_enabled(cx))
                        })
                });

                if let Some(window) = creation_window {
                    window
                        .update(cx, |multi_workspace, _, cx| {
                            if AgentSettings::get_global(cx).threads_sidebar.auto_open {
                                multi_workspace.open_sidebar(cx);
                            } else {
                                // Opening the sidebar is also what pins the
                                // workspace we are about to navigate away from,
                                // so pin it here to keep it in this window.
                                multi_workspace.retain_active_workspace(cx);
                            }
                        })
                        .log_err();
                }
            }
        }

        let open_in_dev_container = open_options.open_in_dev_container;

        if let Some(WorkspaceOpenTarget {
            window: target_window,
            workspace: target_workspace,
            visible: open_visible,
        }) = reuse_target
        {
            let open_task = target_window
                .update(cx, |multi_workspace, window, cx| {
                    window.activate_window();
                    multi_workspace.activate(target_workspace.clone(), None, window, cx);
                    target_workspace.update(cx, |workspace, cx| {
                        if open_in_dev_container {
                            workspace.set_open_in_dev_container(true);
                        }
                        workspace.open_paths(
                            abs_paths,
                            OpenOptions {
                                visible: Some(open_visible),
                                ..Default::default()
                            },
                            None,
                            window,
                            cx,
                        )
                    })
                })?
                .await;

            _ = target_window.update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    for item in open_task.iter().flatten() {
                        if let Err(e) = item {
                            workspace.show_error(format!("Error: {e}"), cx);
                        }
                    }
                });
            });

            Ok(OpenResult {
                window: target_window,
                workspace: target_workspace,
                opened_items: open_task,
            })
        } else {
            let init = if open_in_dev_container {
                Some(Box::new(
                    |workspace: &mut Workspace,
                     _window: &mut Window,
                     _cx: &mut Context<Workspace>| {
                        workspace.set_open_in_dev_container(true);
                    },
                )
                    as Box<
                        dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + Send,
                    >)
            } else {
                None
            };
            let result = cx
                .update(move |cx| {
                    Workspace::new_local(
                        abs_paths,
                        app_state.clone(),
                        creation_window,
                        open_options.env,
                        init,
                        open_options.open_mode,
                        cx,
                    )
                })
                .await;

            if let Ok(ref result) = result {
                result
                    .window
                    .update(cx, |_, window, _cx| {
                        window.activate_window();
                    })
                    .log_err();
            }

            result
        }
    })
}

pub fn open_new(
    open_options: OpenOptions,
    app_state: Arc<AppState>,
    cx: &mut App,
    init: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + 'static + Send,
) -> Task<anyhow::Result<()>> {
    let addition = open_options.open_mode;
    let task = Workspace::new_local(
        Vec::new(),
        app_state,
        open_options.requesting_window,
        open_options.env,
        Some(Box::new(init)),
        addition,
        cx,
    );
    cx.spawn(async move |cx| {
        let OpenResult { window, .. } = task.await?;
        window
            .update(cx, |_, window, _cx| {
                window.activate_window();
            })
            .ok();
        Ok(())
    })
}

pub fn create_and_open_local_file(
    path: &'static Path,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    default_content: impl 'static + Send + FnOnce() -> Rope,
) -> Task<Result<Box<dyn ItemHandle>>> {
    cx.spawn_in(window, async move |workspace, cx| {
        let fs = workspace.read_with(cx, |workspace, _| workspace.app_state().fs.clone())?;
        if !fs.is_file(path).await {
            fs.create_file(path, Default::default()).await?;
            fs.save(path, &default_content(), Default::default())
                .await?;
        }

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.with_local_or_wsl_workspace(window, cx, |workspace, window, cx| {
                    let path = workspace
                        .project
                        .read_with(cx, |project, cx| project.try_windows_path_to_wsl(path, cx));
                    cx.spawn_in(window, async move |workspace, cx| {
                        let path = path.await?;

                        let path = fs.canonicalize(&path).await.unwrap_or(path);

                        let mut items = workspace
                            .update_in(cx, |workspace, window, cx| {
                                workspace.open_paths(
                                    vec![path.to_path_buf()],
                                    OpenOptions {
                                        visible: Some(OpenVisible::None),
                                        ..Default::default()
                                    },
                                    None,
                                    window,
                                    cx,
                                )
                            })?
                            .await;
                        let item = items.pop().flatten();
                        item.with_context(|| format!("path {path:?} is not a file"))?
                    })
                })
            })?
            .await?
            .await
    })
}

pub fn open_remote_project_with_new_connection(
    window: WindowHandle<MultiWorkspace>,
    remote_connection: Arc<dyn RemoteConnection>,
    cancel_rx: oneshot::Receiver<()>,
    delegate: Arc<dyn RemoteClientDelegate>,
    app_state: Arc<AppState>,
    paths: Vec<PathBuf>,
    cx: &mut App,
) -> Task<Result<(Option<Entity<Workspace>>, Vec<Option<Box<dyn ItemHandle>>>)>> {
    cx.spawn(async move |cx| {
        let (workspace_id, serialized_workspace) =
            deserialize_remote_project(remote_connection.connection_options(), paths.clone(), cx)
                .await?;

        let session = match cx
            .update(|cx| {
                remote::RemoteClient::new(
                    ConnectionIdentifier::Workspace(workspace_id.0),
                    remote_connection,
                    cancel_rx,
                    delegate,
                    cx,
                )
            })
            .await?
        {
            Some(result) => result,
            None => return Ok((None, Vec::new())),
        };

        let project = cx.update(|cx| {
            project::Project::remote(
                session,
                app_state.client.clone(),
                app_state.node_runtime.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                true,
                cx,
            )
        });

        let (workspace, items) = open_remote_project_inner(
            project,
            paths,
            workspace_id,
            serialized_workspace,
            app_state,
            window,
            None,
            None,
            cx,
        )
        .await?;
        Ok((Some(workspace), items))
    })
}

pub fn open_remote_project_with_existing_connection(
    connection_options: RemoteConnectionOptions,
    project: Entity<Project>,
    paths: Vec<PathBuf>,
    app_state: Arc<AppState>,
    window: WindowHandle<MultiWorkspace>,
    provisional_project_group_key: Option<ProjectGroupKey>,
    source_workspace: Option<WeakEntity<Workspace>>,
    cx: &mut AsyncApp,
) -> Task<Result<(Entity<Workspace>, Vec<Option<Box<dyn ItemHandle>>>)>> {
    cx.spawn(async move |cx| {
        let (workspace_id, serialized_workspace) =
            deserialize_remote_project(connection_options.clone(), paths.clone(), cx).await?;

        open_remote_project_inner(
            project,
            paths,
            workspace_id,
            serialized_workspace,
            app_state,
            window,
            provisional_project_group_key,
            source_workspace,
            cx,
        )
        .await
    })
}

async fn open_remote_project_inner(
    project: Entity<Project>,
    paths: Vec<PathBuf>,
    workspace_id: WorkspaceId,
    serialized_workspace: Option<SerializedWorkspace>,
    app_state: Arc<AppState>,
    window: WindowHandle<MultiWorkspace>,
    provisional_project_group_key: Option<ProjectGroupKey>,
    source_workspace: Option<WeakEntity<Workspace>>,
    cx: &mut AsyncApp,
) -> Result<(Entity<Workspace>, Vec<Option<Box<dyn ItemHandle>>>)> {
    let mut project_paths_to_open = vec![];
    let mut project_path_errors = vec![];

    for path in paths {
        let result = cx
            .update(|cx| {
                Workspace::project_path_for_path(project.clone(), path.as_path(), true, cx)
            })
            .await;
        match result {
            Ok((_, project_path)) => {
                project_paths_to_open.push((path, Some(project_path)));
            }
            Err(error) => {
                project_path_errors.push(error);
            }
        };
    }

    if project_paths_to_open.is_empty() {
        return Err(project_path_errors.pop().context("no paths given")?);
    }

    let workspace = window.update(cx, |multi_workspace, window, cx| {
        let new_workspace = cx.new(|cx| {
            let mut workspace = Workspace::new(
                Some(workspace_id),
                project.clone(),
                app_state.clone(),
                window,
                cx,
            );
            workspace.update_history(cx);

            if let Some(ref serialized) = serialized_workspace {
                workspace.centered_layout = serialized.centered_layout;
            }

            workspace
        });

        if let Some(project_group_key) = provisional_project_group_key.clone() {
            multi_workspace.activate_provisional_workspace(
                new_workspace.clone(),
                project_group_key,
                window,
                cx,
            );
        } else {
            multi_workspace.activate(new_workspace.clone(), source_workspace, window, cx);
        }
        new_workspace
    })?;

    let db = cx.update(|cx| WorkspaceDb::global(cx));
    let toolchains = db.toolchains(workspace_id).await?;
    for (toolchain, worktree_path, path) in toolchains {
        project
            .update(cx, |this, cx| {
                let Some(worktree_id) =
                    this.find_worktree(&worktree_path, cx)
                        .and_then(|(worktree, rel_path)| {
                            if rel_path.is_empty() {
                                Some(worktree.read(cx).id())
                            } else {
                                None
                            }
                        })
                else {
                    return Task::ready(None);
                };

                this.activate_toolchain(ProjectPath { worktree_id, path }, toolchain, cx)
            })
            .await;
    }

    let items = window
        .update(cx, |_, window, cx| {
            window.activate_window();
            workspace.update(cx, |workspace, cx| {
                open_items(
                    workspace,
                    serialized_workspace,
                    project_paths_to_open,
                    window,
                    cx,
                )
            })
        })?
        .await?;

    if project_path_errors.is_empty()
        && items.iter().all(Option::is_none)
        && let Ok(task) = window.update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| workspace.open_readme(window, cx))
        })
    {
        task.await;
    }

    workspace.update(cx, |workspace, cx| {
        for error in project_path_errors {
            if error.error_code() == proto::ErrorCode::DevServerProjectPathDoesNotExist {
                if let Some(path) = error.error_tag("path") {
                    workspace.show_error(format!("'{path}' does not exist"), cx)
                }
            } else {
                workspace.show_error(format!("{error}"), cx)
            }
        }
    });

    Ok((
        workspace,
        items.into_iter().map(|item| item?.ok()).collect(),
    ))
}

fn deserialize_remote_project(
    connection_options: RemoteConnectionOptions,
    paths: Vec<PathBuf>,
    cx: &AsyncApp,
) -> Task<Result<(WorkspaceId, Option<SerializedWorkspace>)>> {
    let db = cx.update(|cx| WorkspaceDb::global(cx));
    cx.background_spawn(async move {
        let remote_connection_id = db
            .get_or_create_remote_connection(connection_options)
            .await?;

        let serialized_workspace = db.remote_workspace_for_roots(&paths, remote_connection_id);

        let workspace_id = if let Some(workspace_id) =
            serialized_workspace.as_ref().map(|workspace| workspace.id)
        {
            workspace_id
        } else {
            db.next_id().await?
        };

        Ok((workspace_id, serialized_workspace))
    })
}

pub fn join_in_room_project(
    project_id: u64,
    follow_user_id: u64,
    app_state: Arc<AppState>,
    cx: &mut App,
) -> Task<Result<()>> {
    let windows = cx.windows();
    cx.spawn(async move |cx| {
        let existing_window_and_workspace: Option<(
            WindowHandle<MultiWorkspace>,
            Entity<Workspace>,
        )> = windows.into_iter().find_map(|window_handle| {
            window_handle
                .downcast::<MultiWorkspace>()
                .and_then(|window_handle| {
                    window_handle
                        .update(cx, |multi_workspace, _window, cx| {
                            multi_workspace
                                .workspaces()
                                .find(|workspace| {
                                    workspace.read(cx).project().read(cx).remote_id()
                                        == Some(project_id)
                                })
                                .map(|workspace| (window_handle, workspace.clone()))
                        })
                        .unwrap_or(None)
                })
        });

        let multi_workspace_window = if let Some((existing_window, target_workspace)) =
            existing_window_and_workspace
        {
            existing_window
                .update(cx, |multi_workspace, window, cx| {
                    multi_workspace.activate(target_workspace, None, window, cx);
                })
                .ok();
            existing_window
        } else {
            let active_call = cx.update(|cx| GlobalAnyActiveCall::global(cx).clone());
            let project = cx
                .update(|cx| {
                    active_call.0.join_project(
                        project_id,
                        app_state.languages.clone(),
                        app_state.fs.clone(),
                        cx,
                    )
                })
                .await?;

            let window_bounds_override = window_bounds_env_override();
            cx.update(|cx| {
                let mut options = (app_state.build_window_options)(None, cx);
                options.window_bounds = window_bounds_override.map(WindowBounds::Windowed);
                cx.open_window(options, |window, cx| {
                    let workspace = cx.new(|cx| {
                        Workspace::new(Default::default(), project, app_state.clone(), window, cx)
                    });
                    cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
                })
            })?
        };

        multi_workspace_window.update(cx, |multi_workspace, window, cx| {
            cx.activate(true);
            window.activate_window();

            // We set the active workspace above, so this is the correct workspace.
            let workspace = multi_workspace.workspace().clone();
            workspace.update(cx, |workspace, cx| {
                let follow_peer_id = GlobalAnyActiveCall::try_global(cx)
                    .and_then(|call| call.0.peer_id_for_user_in_room(follow_user_id, cx))
                    .or_else(|| {
                        // If we couldn't follow the given user, follow the host instead.
                        let collaborator = workspace
                            .project()
                            .read(cx)
                            .collaborators()
                            .values()
                            .find(|collaborator| collaborator.is_host)?;
                        Some(collaborator.peer_id)
                    });

                if let Some(follow_peer_id) = follow_peer_id {
                    workspace.follow(follow_peer_id, window, cx);
                }
            });
        })?;

        anyhow::Ok(())
    })
}

pub fn reload(cx: &mut App) {
    let should_confirm = WorkspaceSettings::get_global(cx).confirm_quit;
    let mut workspace_windows = cx
        .windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .collect::<Vec<_>>();

    // If multiple windows have unsaved changes, and need a save prompt,
    // prompt in the active window before switching to a different window.
    workspace_windows.sort_by_key(|window| window.is_active(cx) == Some(false));

    let mut prompt = None;
    if let (true, Some(window)) = (should_confirm, workspace_windows.first()) {
        prompt = window
            .update(cx, |_, window, cx| {
                window.prompt(
                    PromptLevel::Info,
                    "Are you sure you want to restart?",
                    None,
                    &["Restart", "Cancel"],
                    cx,
                )
            })
            .ok();
    }

    cx.spawn(async move |cx| {
        if let Some(prompt) = prompt {
            let answer = prompt.await?;
            if answer != 0 {
                return anyhow::Ok(());
            }
        }

        if !prepare_windows_to_quit(&workspace_windows, cx).await {
            return anyhow::Ok(());
        }
        cx.update(|cx| cx.restart());
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

pub async fn prepare_windows_to_quit(
    workspace_windows: &[WindowHandle<MultiWorkspace>],
    cx: &mut AsyncApp,
) -> bool {
    // If the user cancels any save prompt, then keep the app open.
    let mut prepared_windows = Vec::new();
    let mut cancelled = false;
    for window in workspace_windows {
        match prepare_window_to_close(*window, CloseIntent::Quit, cx).await {
            Ok(true) => prepared_windows.push(*window),
            Ok(false) => {
                cancelled = true;
                break;
            }
            Err(error) => {
                log::error!(
                    "failed to prepare window {:?} to close before quitting: {error:#}",
                    window.window_id()
                );
                cancelled = true;
                break;
            }
        }
    }

    if cancelled {
        flush_windows_serialization(&prepared_windows, cx).await;
        for window in prepared_windows {
            window
                .update(cx, |_, window, _cx| {
                    window.remove_window();
                })
                .log_err();
        }
        return false;
    }

    // Flush all pending workspace serialization before quitting so that
    // session_id/window_id are up-to-date in the database.
    flush_windows_serialization(workspace_windows, cx).await;

    true
}

pub(crate) async fn prepare_window_to_close(
    window: WindowHandle<MultiWorkspace>,
    close_intent: CloseIntent,
    cx: &mut AsyncApp,
) -> Result<bool> {
    let active_and_workspaces = window
        .update(cx, |multi_workspace, window, _cx| {
            if close_intent == CloseIntent::Quit {
                window.activate_window();
            }
            (
                multi_workspace.workspace().clone(),
                multi_workspace.workspaces().cloned().collect::<Vec<_>>(),
            )
        })
        .log_err();

    let Some((originally_active, workspaces)) = active_and_workspaces else {
        return Ok(true);
    };

    let mut prepared = anyhow::Ok(true);
    for workspace in workspaces {
        prepared = match window.update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.prepare_to_close(close_intent, window, cx)
            })
        }) {
            Ok(task) => task.await,
            Err(error) => Err(error),
        }
        .with_context(|| format!("preparing workspace {:?} to close", workspace.entity_id()));
        if !matches!(prepared, Ok(true)) {
            break;
        }
    }

    // Re-activate the workspace the user actually had focused so it is the
    // one serialized (and restored on next launch) as active, rather than
    // whichever happened to be last.
    window
        .update(cx, |multi_workspace, window, cx| {
            if !matches!(prepared, Ok(true)) {
                for workspace in multi_workspace.workspaces() {
                    workspace.update(cx, |workspace, _| {
                        workspace.removing = false;
                    });
                }
            }
            multi_workspace.activate(originally_active, None, window, cx);
        })
        .log_err();

    prepared
}

pub async fn flush_windows_serialization(
    workspace_windows: &[WindowHandle<MultiWorkspace>],
    cx: &mut AsyncApp,
) {
    let flush_tasks = collect_flush_tasks(workspace_windows, cx);
    futures::future::join_all(flush_tasks).await;
}

fn flush_windows_serialization_on_quit(cx: &mut App) -> impl Future<Output = ()> + use<> {
    let workspace_windows = cx
        .windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .collect::<Vec<_>>();
    let flush_tasks = collect_flush_tasks(&workspace_windows, cx);
    async move {
        futures::future::join_all(flush_tasks).await;
    }
}

fn collect_flush_tasks(
    workspace_windows: &[WindowHandle<MultiWorkspace>],
    cx: &mut impl AppContext,
) -> Vec<Task<()>> {
    let mut flush_tasks = Vec::new();
    for window in workspace_windows {
        window
            .update(cx, |multi_workspace, window, cx| {
                flush_tasks.extend(multi_workspace.flush_pending_serialization(window, cx));
            })
            .with_context(|| {
                format!(
                    "flushing pending serialization for window {:?}",
                    window.window_id()
                )
            })
            .log_err();
    }
    flush_tasks
}

fn parse_pixel_position_env_var(value: &str) -> Option<Point<Pixels>> {
    let mut parts = value.split(',');
    let x: usize = parts.next()?.parse().ok()?;
    let y: usize = parts.next()?.parse().ok()?;
    Some(point(px(x as f32), px(y as f32)))
}

fn parse_pixel_size_env_var(value: &str) -> Option<Size<Pixels>> {
    let mut parts = value.split(',');
    let width: usize = parts.next()?.parse().ok()?;
    let height: usize = parts.next()?.parse().ok()?;
    Some(size(px(width as f32), px(height as f32)))
}

/// Add client-side decorations (rounded corners, shadows, resize handling) when
/// appropriate.
pub fn client_side_decorations(
    element: impl IntoElement,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    client_side_decorations_with_rounded_corners(
        element,
        Corners {
            top_left: true,
            top_right: true,
            bottom_right: true,
            bottom_left: true,
        },
        window,
        cx,
    )
}

pub(crate) fn client_side_decorations_with_rounded_corners(
    element: impl IntoElement,
    rounded_corners: Corners<bool>,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    let decorations = window.window_decorations();
    let is_resizable = window.is_resizable();
    let tiling = match decorations {
        Decorations::Server => Tiling::default(),
        Decorations::Client { tiling } => tiling,
    };
    let radius = |rounded| {
        if rounded {
            theme::CLIENT_SIDE_DECORATION_ROUNDING
        } else {
            px(0.0)
        }
    };
    let corner_radii = Corners {
        top_left: radius(rounded_corners.top_left && !tiling.top && !tiling.left),
        top_right: radius(rounded_corners.top_right && !tiling.top && !tiling.right),
        bottom_left: radius(rounded_corners.bottom_left && !tiling.bottom && !tiling.left),
        bottom_right: radius(rounded_corners.bottom_right && !tiling.bottom && !tiling.right),
    };

    match decorations {
        Decorations::Client { .. } => {
            window.set_client_inset(theme::CLIENT_SIDE_DECORATION_SHADOW);
            window.set_client_corner_radii(corner_radii);
        }
        Decorations::Server => {
            window.set_client_inset(px(0.0));
            window.set_client_corner_radii(Corners::default());
        }
    }

    struct GlobalResizeEdge(ResizeEdge);
    impl Global for GlobalResizeEdge {}

    div()
        .id("window-backdrop")
        .bg(transparent_black())
        .map(|div| match decorations {
            Decorations::Server => div,
            Decorations::Client { .. } => with_corner_radii(div, corner_radii)
                .when(!tiling.top, |div| {
                    div.pt(theme::CLIENT_SIDE_DECORATION_SHADOW)
                })
                .when(!tiling.bottom, |div| {
                    div.pb(theme::CLIENT_SIDE_DECORATION_SHADOW)
                })
                .when(!tiling.left, |div| {
                    div.pl(theme::CLIENT_SIDE_DECORATION_SHADOW)
                })
                .when(!tiling.right, |div| {
                    div.pr(theme::CLIENT_SIDE_DECORATION_SHADOW)
                })
                .when(is_resizable, |div| {
                    div.on_mouse_move(move |e, window, cx| {
                        let size = window.window_bounds().get_bounds().size;
                        let pos = e.position;

                        let new_edge =
                            resize_edge(pos, theme::CLIENT_SIDE_DECORATION_SHADOW, size, tiling);

                        let edge = cx.try_global::<GlobalResizeEdge>();
                        if new_edge != edge.map(|edge| edge.0) {
                            window
                                .window_handle()
                                .update(cx, |workspace, _, cx| {
                                    cx.notify(workspace.entity_id());
                                })
                                .ok();
                        }
                    })
                    .on_mouse_down(MouseButton::Left, move |e, window, _| {
                        let size = window.window_bounds().get_bounds().size;
                        let pos = e.position;

                        let edge = match resize_edge(
                            pos,
                            theme::CLIENT_SIDE_DECORATION_SHADOW,
                            size,
                            tiling,
                        ) {
                            Some(value) => value,
                            None => return,
                        };

                        window.start_window_resize(edge);
                    })
                }),
        })
        .size_full()
        .child(
            div()
                .cursor(CursorStyle::Arrow)
                .map(|div| match decorations {
                    Decorations::Server => div,
                    Decorations::Client { .. } => with_corner_radii(div, corner_radii)
                        .border_color(cx.theme().colors().border)
                        .when(!tiling.top, |div| {
                            div.border_t(theme::CLIENT_SIDE_DECORATION_BORDER)
                        })
                        .when(!tiling.bottom, |div| {
                            div.border_b(theme::CLIENT_SIDE_DECORATION_BORDER)
                        })
                        .when(!tiling.left, |div| {
                            div.border_l(theme::CLIENT_SIDE_DECORATION_BORDER)
                        })
                        .when(!tiling.right, |div| {
                            div.border_r(theme::CLIENT_SIDE_DECORATION_BORDER)
                        })
                        .when(!tiling.is_tiled(), |div| {
                            div.shadow(vec![
                                gpui::BoxShadow::new(
                                    px(0.),
                                    px(0.),
                                    Hsla {
                                        h: 0.,
                                        s: 0.,
                                        l: 0.,
                                        a: 0.4,
                                    },
                                )
                                .blur_radius(theme::CLIENT_SIDE_DECORATION_SHADOW / 2.),
                            ])
                        }),
                })
                .on_mouse_move(|_e, _, cx| {
                    cx.stop_propagation();
                })
                .size_full()
                .child(element),
        )
        .map(|div| match decorations {
            Decorations::Server => div,
            Decorations::Client { tiling, .. } if is_resizable => div.child(
                canvas(
                    |_bounds, window, _| {
                        window.insert_hitbox(
                            Bounds::new(
                                point(px(0.0), px(0.0)),
                                window.window_bounds().get_bounds().size,
                            ),
                            HitboxBehavior::Normal,
                        )
                    },
                    move |_bounds, hitbox, window, cx| {
                        let mouse = window.mouse_position();
                        let size = window.window_bounds().get_bounds().size;
                        let Some(edge) =
                            resize_edge(mouse, theme::CLIENT_SIDE_DECORATION_SHADOW, size, tiling)
                        else {
                            return;
                        };
                        cx.set_global(GlobalResizeEdge(edge));
                        window.set_cursor_style(
                            match edge {
                                ResizeEdge::Top | ResizeEdge::Bottom => CursorStyle::ResizeUpDown,
                                ResizeEdge::Left | ResizeEdge::Right => {
                                    CursorStyle::ResizeLeftRight
                                }
                                ResizeEdge::TopLeft | ResizeEdge::BottomRight => {
                                    CursorStyle::ResizeUpLeftDownRight
                                }
                                ResizeEdge::TopRight | ResizeEdge::BottomLeft => {
                                    CursorStyle::ResizeUpRightDownLeft
                                }
                            },
                            &hitbox,
                        );
                    },
                )
                .size_full()
                .absolute(),
            ),
            Decorations::Client { .. } => div,
        })
}

fn with_corner_radii<E: Styled>(element: E, corner_radii: Corners<Pixels>) -> E {
    element
        .rounded_tl(corner_radii.top_left)
        .rounded_tr(corner_radii.top_right)
        .rounded_bl(corner_radii.bottom_left)
        .rounded_br(corner_radii.bottom_right)
}

fn resize_edge(
    pos: Point<Pixels>,
    shadow_size: Pixels,
    window_size: Size<Pixels>,
    tiling: Tiling,
) -> Option<ResizeEdge> {
    let bounds = Bounds::new(Point::default(), window_size).inset(shadow_size * 1.5);
    if bounds.contains(&pos) {
        return None;
    }

    let corner_size = size(shadow_size * 1.5, shadow_size * 1.5);
    let top_left_bounds = Bounds::new(Point::new(px(0.), px(0.)), corner_size);
    if !tiling.top && top_left_bounds.contains(&pos) {
        return Some(ResizeEdge::TopLeft);
    }

    let top_right_bounds = Bounds::new(
        Point::new(window_size.width - corner_size.width, px(0.)),
        corner_size,
    );
    if !tiling.top && top_right_bounds.contains(&pos) {
        return Some(ResizeEdge::TopRight);
    }

    let bottom_left_bounds = Bounds::new(
        Point::new(px(0.), window_size.height - corner_size.height),
        corner_size,
    );
    if !tiling.bottom && bottom_left_bounds.contains(&pos) {
        return Some(ResizeEdge::BottomLeft);
    }

    let bottom_right_bounds = Bounds::new(
        Point::new(
            window_size.width - corner_size.width,
            window_size.height - corner_size.height,
        ),
        corner_size,
    );
    if !tiling.bottom && bottom_right_bounds.contains(&pos) {
        return Some(ResizeEdge::BottomRight);
    }

    if !tiling.top && pos.y < shadow_size {
        Some(ResizeEdge::Top)
    } else if !tiling.bottom && pos.y > window_size.height - shadow_size {
        Some(ResizeEdge::Bottom)
    } else if !tiling.left && pos.x < shadow_size {
        Some(ResizeEdge::Left)
    } else if !tiling.right && pos.x > window_size.width - shadow_size {
        Some(ResizeEdge::Right)
    } else {
        None
    }
}

fn join_pane_into_active(
    active_pane: &Entity<Pane>,
    pane: &Entity<Pane>,
    window: &mut Window,
    cx: &mut App,
) {
    if pane == active_pane {
    } else if pane.read(cx).items_len() == 0 {
        pane.update(cx, |_, cx| {
            cx.emit(pane::Event::Remove {
                focus_on_pane: None,
            });
        })
    } else {
        move_all_items(pane, active_pane, window, cx);
    }
}

fn move_all_items(
    from_pane: &Entity<Pane>,
    to_pane: &Entity<Pane>,
    window: &mut Window,
    cx: &mut App,
) {
    let destination_is_different = from_pane != to_pane;
    let mut moved_items = 0;
    for (item_ix, item_handle) in from_pane
        .read(cx)
        .items()
        .enumerate()
        .map(|(ix, item)| (ix, item.clone()))
        .collect::<Vec<_>>()
    {
        let ix = item_ix - moved_items;
        if destination_is_different {
            // Close item from previous pane
            from_pane.update(cx, |source, cx| {
                source.remove_item_and_focus_on_pane(ix, false, to_pane.clone(), window, cx);
            });
            moved_items += 1;
        }

        // This automatically removes duplicate items in the pane
        to_pane.update(cx, |destination, cx| {
            destination.add_item(item_handle, true, true, None, window, cx);
            window.focus(&destination.focus_handle(cx), cx)
        });
    }
}

const CENTER_EDGE_DROP_SIZE: Pixels = px(28.);

/// Shows where the column or row dropped at the center's edge will go.
fn render_center_edge_highlight(direction: SplitDirection, cx: &App) -> impl IntoElement {
    let size = relative(0.25);
    let highlight = div()
        .absolute()
        .bg(cx.theme().colors().drop_target_background)
        .border_2()
        .border_color(cx.theme().colors().drop_target_border)
        .rounded_lg();
    match direction {
        SplitDirection::Up => highlight.top_0().left_0().right_0().h(size),
        SplitDirection::Down => highlight.bottom_0().left_0().right_0().h(size),
        SplitDirection::Left => highlight.top_0().bottom_0().left_0().w(size),
        SplitDirection::Right => highlight.top_0().bottom_0().right_0().w(size),
    }
}

pub fn move_item(
    source: &Entity<Pane>,
    destination: &Entity<Pane>,
    item_id_to_move: EntityId,
    destination_index: usize,
    activate: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((item_ix, item_handle)) = source
        .read(cx)
        .items()
        .enumerate()
        .find(|(_, item_handle)| item_handle.item_id() == item_id_to_move)
        .map(|(ix, item)| (ix, item.clone()))
    else {
        // Tab was closed during drag
        return;
    };

    let moved_kind = item_handle.content_kind(cx);

    if source != destination {
        // Close item from previous pane
        source.update(cx, |source, cx| {
            source.remove_item_and_focus_on_pane(item_ix, false, destination.clone(), window, cx);
        });

        // Dragging is how the layout is authored, so the destination for this kind of
        // content follows the drag — but only once the source is out of that business.
        // Pulling one of three terminals into a new column must not redirect the other
        // two; pulling the last one must.
        if let Some(kind) = moved_kind
            && source.read(cx).accepts_kind(&kind)
            && !source
                .read(cx)
                .items()
                .any(|item| item.content_kind(cx).as_ref() == Some(&kind))
        {
            let retained = source
                .read(cx)
                .accepts_kinds()
                .iter()
                .filter(|existing| **existing != kind)
                .cloned()
                .collect::<Vec<_>>();
            source.update(cx, |source, cx| source.set_accepts_kinds(retained, cx));

            let mut destination_kinds = destination.read(cx).accepts_kinds().to_vec();
            if !destination_kinds.contains(&kind) {
                destination_kinds.push(kind);
                destination.update(cx, |destination, cx| {
                    destination.set_accepts_kinds(destination_kinds, cx)
                });
            }
        }
    }

    // This automatically removes duplicate items in the pane
    destination.update(cx, |destination, cx| {
        destination.add_item_inner(
            item_handle,
            activate,
            activate,
            activate,
            Some(destination_index),
            window,
            cx,
        );
        if activate {
            window.focus(&destination.focus_handle(cx), cx)
        }
    });
}

pub fn move_active_item(
    source: &Entity<Pane>,
    destination: &Entity<Pane>,
    focus_destination: bool,
    close_if_empty: bool,
    window: &mut Window,
    cx: &mut App,
) {
    if source == destination {
        return;
    }
    let Some(active_item) = source.read(cx).active_item() else {
        return;
    };
    source.update(cx, |source_pane, cx| {
        let item_id = active_item.item_id();
        source_pane.remove_item(item_id, false, close_if_empty, window, cx);
        destination.update(cx, |target_pane, cx| {
            target_pane.add_item(
                active_item,
                focus_destination,
                focus_destination,
                Some(target_pane.items_len()),
                window,
                cx,
            );
        });
    });
}

pub fn clone_active_item(
    workspace_id: Option<WorkspaceId>,
    source: &Entity<Pane>,
    destination: &Entity<Pane>,
    focus_destination: bool,
    window: &mut Window,
    cx: &mut App,
) {
    if source == destination {
        return;
    }
    let Some(active_item) = source.read(cx).active_item() else {
        return;
    };
    if !active_item.can_split(cx) {
        return;
    }
    let destination = destination.downgrade();
    let task = active_item.clone_on_split(workspace_id, window, cx);
    window
        .spawn(cx, async move |cx| {
            let Some(clone) = task.await else {
                return;
            };
            destination
                .update_in(cx, |target_pane, window, cx| {
                    target_pane.add_item(
                        clone,
                        focus_destination,
                        focus_destination,
                        Some(target_pane.items_len()),
                        window,
                        cx,
                    );
                })
                .log_err();
        })
        .detach();
}

#[derive(Debug)]
pub struct WorkspacePosition {
    pub window_bounds: Option<WindowBounds>,
    pub display: Option<Uuid>,
    pub centered_layout: bool,
}

pub fn remote_workspace_position_from_db(
    connection_options: RemoteConnectionOptions,
    paths_to_open: &[PathBuf],
    cx: &App,
) -> Task<Result<WorkspacePosition>> {
    let paths = paths_to_open.to_vec();
    let db = WorkspaceDb::global(cx);
    let kvp = db::kvp::KeyValueStore::global(cx);

    cx.background_spawn(async move {
        let remote_connection_id = db
            .get_or_create_remote_connection(connection_options)
            .await
            .context("fetching serialized ssh project")?;
        let serialized_workspace = db.remote_workspace_for_roots(&paths, remote_connection_id);

        let (window_bounds, display) = if let Some(bounds) = window_bounds_env_override() {
            (Some(WindowBounds::Windowed(bounds)), None)
        } else {
            let restorable_bounds = serialized_workspace
                .as_ref()
                .and_then(|workspace| {
                    Some((workspace.display?, workspace.window_bounds.map(|b| b.0)?))
                })
                .or_else(|| persistence::read_default_window_bounds(&kvp));

            if let Some((serialized_display, serialized_bounds)) = restorable_bounds {
                (Some(serialized_bounds), Some(serialized_display))
            } else {
                (None, None)
            }
        };

        let centered_layout = serialized_workspace
            .as_ref()
            .map(|w| w.centered_layout)
            .unwrap_or(false);

        Ok(WorkspacePosition {
            window_bounds,
            display,
            centered_layout,
        })
    })
}

pub fn with_active_or_new_workspace(
    cx: &mut App,
    f: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + Send + 'static,
) {
    match cx
        .active_window()
        .and_then(|w| w.downcast::<MultiWorkspace>())
    {
        Some(multi_workspace) => {
            cx.defer(move |cx| {
                multi_workspace
                    .update(cx, |multi_workspace, window, cx| {
                        let workspace = multi_workspace.workspace().clone();
                        workspace.update(cx, |workspace, cx| f(workspace, window, cx));
                    })
                    .log_err();
            });
        }
        None => {
            let app_state = AppState::global(cx);
            open_new(
                OpenOptions::default(),
                app_state,
                cx,
                move |workspace, window, cx| f(workspace, window, cx),
            )
            .detach_and_log_err(cx);
        }
    }
}

/// Reads a panel's pixel size from its legacy KVP format and deletes the legacy
/// key. This migration path only runs once per panel per workspace.
fn load_legacy_panel_size(
    panel_key: &str,
    dock_position: DockPosition,
    workspace: &Workspace,
    cx: &mut App,
) -> Option<Pixels> {
    #[derive(Deserialize)]
    struct LegacyPanelState {
        #[serde(default)]
        width: Option<Pixels>,
        #[serde(default)]
        height: Option<Pixels>,
    }

    let workspace_id = workspace
        .database_id()
        .map(|id| i64::from(id).to_string())
        .or_else(|| workspace.session_id())?;

    let legacy_key = match panel_key {
        "ProjectPanel" => {
            format!("{}-{:?}", "ProjectPanel", workspace_id)
        }
        "OutlinePanel" => {
            format!("{}-{:?}", "OutlinePanel", workspace_id)
        }
        "GitPanel" => {
            format!("{}-{:?}", "GitPanel", workspace_id)
        }
        "TerminalPanel" => {
            format!("{:?}-{:?}", "TerminalPanel", workspace_id)
        }
        _ => return None,
    };

    let kvp = db::kvp::KeyValueStore::global(cx);
    let json = kvp.read_kvp(&legacy_key).log_err().flatten()?;
    let state = serde_json::from_str::<LegacyPanelState>(&json).log_err()?;
    let size = match dock_position {
        DockPosition::Bottom => state.height,
        DockPosition::Left | DockPosition::Devices | DockPosition::Right => state.width,
    }?;

    cx.background_spawn(async move { kvp.delete_kvp(legacy_key).await })
        .detach_and_log_err(cx);

    Some(size)
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

    use super::*;
    use crate::{
        dock::{PanelEvent, test::TestPanel},
        invalid_item_view::InvalidItemView,
        item::{
            ItemBufferKind, ItemEvent,
            test::{TestItem, TestProjectItem},
        },
        persistence::model::DockData,
    };
    use fs::{FakeFs, RemoveOptions};
    use gpui::{
        DismissEvent, Empty, EventEmitter, FocusHandle, Focusable, Modifiers, Render,
        TestAppContext, UpdateGlobal, VisualTestContext, px,
    };
    use project::{Project, ProjectEntryId, WorktreeId};
    use serde_json::json;
    use settings::{SettingsStore, SplicingVec};
    use util::path;
    use util::rel_path::rel_path;

    #[test]
    fn test_render_window_title_format_omits_empty_segments() {
        let context = WindowTitleContext {
            project_name: "project".to_string(),
            file_name: None,
            file_path: Some("/tmp/project/src/main.rs".to_string()),
            relative_path: Some("src/main.rs".to_string()),
            file_stem: Some("main".to_string()),
            remote_name: Some("nickname".to_string()),
            remote_host: Some("example.com".to_string()),
            app_name: "Zed",
            branch: Some("main".to_string()),
        };

        assert_eq!(
            render_window_title_format(
                "${projectName}${separator}${fileName}${separator}${remoteHost}",
                " — ",
                &context,
            ),
            "project — example.com"
        );
        assert_eq!(
            render_window_title_format(
                "${fileName}${separator}${projectName}${separator}${remoteName}",
                " — ",
                &context,
            ),
            "project — nickname"
        );
        assert_eq!(
            render_window_title_format(
                "${projectName}${separator}${relativePath}${separator}${remoteName}${separator}${remoteHost}",
                " — ",
                &context,
            ),
            "project — src/main.rs — nickname — example.com"
        );
        assert_eq!(
            render_window_title_format(
                "${projectName}${separator}${remoteHost}${separator}${fileName}",
                " | ",
                &context,
            ),
            "project | example.com"
        );
        assert_eq!(
            render_window_title_format("${projectName}${separator}", " — ", &context),
            "project"
        );
        assert_eq!(
            render_window_title_format("${projectName}${separator}${fileStem}", " — ", &context),
            "project — main"
        );
    }

    #[test]
    fn test_render_window_title_format_omits_unknown_variables() {
        let context = WindowTitleContext {
            project_name: "project".to_string(),
            file_name: Some("main.rs".to_string()),
            file_path: Some("/tmp/project/src/main.rs".to_string()),
            relative_path: Some("src/main.rs".to_string()),
            file_stem: Some("main".to_string()),
            remote_name: None,
            remote_host: None,
            app_name: "Zed",
            branch: None,
        };

        assert_eq!(
            render_window_title_format(
                "${projectName}${separator}${typoName}${separator}${fileName}",
                " — ",
                &context,
            ),
            "project — main.rs"
        );
        assert_eq!(
            render_window_title_format("${typoName}", " — ", &context),
            ""
        );
    }

    #[test]
    fn test_render_window_title_format_renders_new_variables() {
        let context = WindowTitleContext {
            project_name: "project".to_string(),
            app_name: "Zed",
            branch: Some("feature/foo".to_string()),
            ..Default::default()
        };

        assert_eq!(
            render_window_title_format("${projectName}${separator}${appName}", " — ", &context),
            "project — Zed"
        );
        assert_eq!(
            render_window_title_format("${projectName}${separator}${branch}", " — ", &context),
            "project — feature/foo"
        );
    }

    #[test]
    fn test_window_title_needs_from_template() {
        let default = WindowTitleNeeds::from_template("${projectName}${separator}${fileName}");
        assert!(!default.file_path);
        assert!(!default.relative_path);
        assert!(!default.file_stem);
        assert!(!default.remote);
        assert!(!default.app_name);
        assert!(!default.branch);

        let all = WindowTitleNeeds::from_template(
            "${filePath} ${relativePath} ${fileStem} ${remoteName} ${remoteHost} ${appName} ${branch}",
        );
        assert!(all.file_path);
        assert!(all.relative_path);
        assert!(all.file_stem);
        assert!(all.remote);
        assert!(all.app_name);
        assert!(all.branch);

        // `remote` is shared between the two remote-* placeholders; either one
        // flips the flag on its own.
        assert!(WindowTitleNeeds::from_template("${remoteName}").remote);
        assert!(WindowTitleNeeds::from_template("${remoteHost}").remote);
        assert!(!WindowTitleNeeds::from_template("${projectName}").remote);

        // Substrings and unrelated text must not trigger the expensive path.
        let noise = WindowTitleNeeds::from_template("filePath relativePath remote ${projectName}");
        assert!(!noise.file_path);
        assert!(!noise.relative_path);
        assert!(!noise.remote);
        assert!(!noise.branch);
    }

    #[gpui::test]
    #[ignore = "Asylum draws the title bar in the dock header, so the workspace never tracks titlebar_focus_handle"]
    async fn test_clearing_title_bar_restores_editor_focus(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let title_bar = cx.new(|cx| TestItem::new(cx));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.set_titlebar_item(title_bar.clone().into(), window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            window.focus(&workspace.titlebar_focus_handle, cx);
            assert!(workspace.titlebar_focus_handle.contains_focused(window, cx));

            workspace.clear_titlebar_item(window, cx);
            assert!(workspace.titlebar_item().is_none());
            assert!(workspace.active_pane.focus_handle(cx).is_focused(window));

            workspace.clear_titlebar_item(window, cx);
            assert!(workspace.active_pane.focus_handle(cx).is_focused(window));
        });

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            workspace.set_titlebar_item(title_bar.into(), window, cx);
            let panel =
                cx.new(|cx| TestPanel::new_with_activation_child(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.toggle_dock(DockPosition::Right, window, cx);
            panel
        });
        cx.run_until_parked();
        panel.update(cx, |_, cx| cx.emit(PanelEvent::ZoomIn));
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            window.focus(&workspace.titlebar_focus_handle, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Right));
            workspace.clear_titlebar_item(window, cx);
        });
        cx.run_until_parked();
        workspace.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.titlebar_item().is_none());
            assert!(workspace.right_dock().read(cx).is_open());
            assert_eq!(workspace.zoomed, Some(panel.to_any().downgrade()));
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Right));
            assert!(
                panel
                    .read(cx)
                    .activation_focus_handle
                    .as_ref()
                    .unwrap()
                    .is_focused(window)
            );
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });
    }

    #[gpui::test]
    async fn test_tab_disambiguation(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        // Adding an item with no ambiguity renders the tab without detail.
        let item1 = cx.new(|cx| {
            let mut item = TestItem::new(cx);
            item.tab_descriptions = Some(vec!["c", "b1/c", "a/b1/c"]);
            item
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item1.clone()), None, true, window, cx);
        });
        item1.read_with(cx, |item, _| assert_eq!(item.tab_detail.get(), Some(0)));

        // Adding an item that creates ambiguity increases the level of detail on
        // both tabs.
        let item2 = cx.new_window_entity(|_window, cx| {
            let mut item = TestItem::new(cx);
            item.tab_descriptions = Some(vec!["c", "b2/c", "a/b2/c"]);
            item
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item2.clone()), None, true, window, cx);
        });
        item1.read_with(cx, |item, _| assert_eq!(item.tab_detail.get(), Some(1)));
        item2.read_with(cx, |item, _| assert_eq!(item.tab_detail.get(), Some(1)));

        // Adding an item that creates ambiguity increases the level of detail only
        // on the ambiguous tabs. In this case, the ambiguity can't be resolved so
        // we stop at the highest detail available.
        let item3 = cx.new(|cx| {
            let mut item = TestItem::new(cx);
            item.tab_descriptions = Some(vec!["c", "b2/c", "a/b2/c"]);
            item
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item3.clone()), None, true, window, cx);
        });
        item1.read_with(cx, |item, _| assert_eq!(item.tab_detail.get(), Some(1)));
        item2.read_with(cx, |item, _| assert_eq!(item.tab_detail.get(), Some(3)));
        item3.read_with(cx, |item, _| assert_eq!(item.tab_detail.get(), Some(3)));
    }

    #[gpui::test]
    async fn test_tracking_active_path(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root1",
            json!({
                "one.txt": "",
                "two.txt": "",
            }),
        )
        .await;
        fs.insert_tree(
            "/root2",
            json!({
                "three.txt": "",
            }),
        )
        .await;

        let project = Project::test(fs, ["root1".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let worktree_id = project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        let item1 = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "one.txt", cx)])
        });
        let item2 = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(2, "two.txt", cx)])
        });

        // Add an item to an empty pane
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item1), None, true, window, cx)
        });
        project.update(cx, |project, cx| {
            assert_eq!(
                project.active_entry(),
                project
                    .entry_for_path(&(worktree_id, rel_path("one.txt")).into(), cx)
                    .map(|e| e.id)
            );
        });
        assert_eq!(cx.window_title().as_deref(), Some("root1 — one.txt"));

        // Add a second item to a non-empty pane
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item2), None, true, window, cx)
        });
        assert_eq!(cx.window_title().as_deref(), Some("root1 — two.txt"));
        project.update(cx, |project, cx| {
            assert_eq!(
                project.active_entry(),
                project
                    .entry_for_path(&(worktree_id, rel_path("two.txt")).into(), cx)
                    .map(|e| e.id)
            );
        });

        // Close the active item
        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(&Default::default(), window, cx)
        })
        .await
        .unwrap();
        assert_eq!(cx.window_title().as_deref(), Some("root1 — one.txt"));
        project.update(cx, |project, cx| {
            assert_eq!(
                project.active_entry(),
                project
                    .entry_for_path(&(worktree_id, rel_path("one.txt")).into(), cx)
                    .map(|e| e.id)
            );
        });

        // Add a project folder
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree("root2", true, cx)
            })
            .await
            .unwrap();
        assert_eq!(cx.window_title().as_deref(), Some("root1, root2 — one.txt"));

        // Remove a project folder
        project.update(cx, |project, cx| project.remove_worktree(worktree_id, cx));
        assert_eq!(cx.window_title().as_deref(), Some("root2 — one.txt"));
    }

    #[gpui::test]
    async fn test_document_path_updates_with_active_item(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                "one.txt": "",
                "two.txt": "",
            }),
        )
        .await;

        let project = Project::test(fs, ["root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let worktree_id = project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        let item1 = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[new_test_project_item(
                1,
                "one.txt",
                worktree_id,
                cx,
            )])
        });
        let item2 = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[new_test_project_item(
                2,
                "two.txt",
                worktree_id,
                cx,
            )])
        });

        // Initially no document path
        assert_eq!(cx.document_path(), None);

        // Add an item - document path should be set
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item1), None, true, window, cx)
        });
        assert_eq!(
            cx.document_path(),
            Some(std::path::PathBuf::from("root/one.txt"))
        );

        // Add a second item - document path should update
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item2), None, true, window, cx)
        });
        assert_eq!(
            cx.document_path(),
            Some(std::path::PathBuf::from("root/two.txt"))
        );

        // Close the active item - document path should revert to first item
        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(&Default::default(), window, cx)
        })
        .await
        .unwrap();
        assert_eq!(
            cx.document_path(),
            Some(std::path::PathBuf::from("root/one.txt"))
        );

        // Close all items - document path should be cleared
        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(&Default::default(), window, cx)
        })
        .await
        .unwrap();
        assert_eq!(cx.document_path(), None);
    }

    #[gpui::test]
    async fn test_window_title_format_setting(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, ["root1".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "src/one.txt", cx)])
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx)
        });
        assert_eq!(cx.window_title().as_deref(), Some("root1 — one.txt"));

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.window_title_format =
                        Some("${projectName}${separator}${relativePath}".to_string());
                })
            });
        });
        cx.executor().run_until_parked();
        // `${relativePath}` renders with the project's path style, which uses
        // `\` separators on Windows.
        let expected_relative_path = cx.update(|_, cx| {
            let path_style = project.read(cx).path_style(cx);
            rel_path("src/one.txt").display(path_style).to_string()
        });
        assert_eq!(
            cx.window_title().as_deref(),
            Some(format!("root1 — {expected_relative_path}").as_str())
        );

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.close_panel_on_toggle = Some(true);
                })
            });
        });
        cx.executor().run_until_parked();
        assert_eq!(
            cx.window_title().as_deref(),
            Some(format!("root1 — {expected_relative_path}").as_str())
        );

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.window_title_separator = Some(" | ".to_string());
                })
            });
        });
        cx.executor().run_until_parked();
        assert_eq!(
            cx.window_title().as_deref(),
            Some(format!("root1 | {expected_relative_path}").as_str())
        );

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.window_title_format =
                        Some("${projectName}${separator}${remoteHost}".to_string());
                })
            });
        });
        cx.executor().run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root1"));

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.window_title_format = Some("${typoName}".to_string());
                })
            });
        });
        cx.executor().run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root1 | one.txt"));

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.window_title_format = Some("  ".to_string());
                })
            });
        });
        cx.executor().run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root1 | one.txt"));

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.window_title_format = Some(" ${remoteHost}".to_string());
                })
            });
        });
        cx.executor().run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root1 | one.txt"));
    }

    #[gpui::test]
    async fn test_window_title_format_path_variables(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root1"), json!({ "src": { "one.txt": "" } }))
            .await;
        fs.insert_tree(path!("/root2"), json!({})).await;
        let project = Project::test(
            fs.clone(),
            [path!("/root1").as_ref(), path!("/root2").as_ref()],
            cx,
        )
        .await;
        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.window_title_format = Some(
                        "${appName}${separator}${projectName}${separator}${fileStem}${separator}${filePath}"
                            .to_string(),
                    );
                })
            });
        });
        cx.executor().run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("Asylum — root1, root2"));

        let item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new_in_worktree(
                1,
                "src/one.txt",
                worktree_id,
                cx,
            )])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx)
        });
        cx.executor().run_until_parked();
        let expected_file_path = path!("/root1/src/one.txt");
        assert_eq!(
            cx.window_title().as_deref(),
            Some(format!("Asylum — root1, root2 — one — {expected_file_path}").as_str())
        );
    }

    #[gpui::test]
    async fn test_window_title_format_empty_project(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (_workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.window_title_format = Some("${fileName}".to_string());
                })
            });
        });
        cx.executor().run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("empty project"));
    }

    #[gpui::test]
    async fn test_window_title_format_branch(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root1"), json!({ ".git": {}, "a.txt": "" }))
            .await;
        fs.set_branch_name(Path::new(path!("/root1/.git")), Some("main"));
        let project = Project::test(fs.clone(), [path!("/root1").as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.window_title_format = Some(
                        "${projectName}${separator}${branch}${separator}${fileName}".to_string(),
                    );
                })
            });
        });
        cx.executor().run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root1 — main"));

        let item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "a.txt", cx)])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx)
        });
        cx.executor().run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root1 — main — a.txt"));

        fs.set_branch_name(Path::new(path!("/root1/.git")), Some("feature"));
        cx.executor().run_until_parked();
        assert_eq!(
            cx.window_title().as_deref(),
            Some("root1 — feature — a.txt")
        );

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.window_title_format =
                        Some("${projectName}${separator}${fileName}".to_string());
                })
            });
        });
        cx.executor().run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root1 — a.txt"));

        fs.set_branch_name(Path::new(path!("/root1/.git")), Some("other"));
        cx.executor().run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root1 — a.txt"));
    }

    #[gpui::test]
    async fn test_window_title_collab_indicator_remains_appended(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, ["root1".as_ref()], cx).await;
        project.update(cx, |project, _| project.mark_as_collab_for_testing());
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "src/one.txt", cx)])
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx)
        });

        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.window_title_format =
                        Some("${projectName}${separator}${fileName}".to_string());
                })
            });
        });
        cx.executor().run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root1 — one.txt ↙"));
    }

    #[gpui::test]
    async fn test_close_window(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "one": "" })).await;

        let project = Project::test(fs, ["root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        // When there are no dirty items, there's nothing to do.
        let item1 = cx.new(TestItem::new);
        workspace.update_in(cx, |w, window, cx| {
            w.add_item_to_active_pane(Box::new(item1.clone()), None, true, window, cx)
        });
        let task = workspace.update_in(cx, |w, window, cx| {
            w.prepare_to_close(CloseIntent::CloseWindow, window, cx)
        });
        assert!(task.await.unwrap());

        // When there are dirty untitled items, prompt to save each one. If the user
        // cancels any prompt, then abort.
        let item2 = cx.new(|cx| TestItem::new(cx).with_dirty(true));
        let item3 = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
        });
        workspace.update_in(cx, |w, window, cx| {
            w.add_item_to_active_pane(Box::new(item2.clone()), None, true, window, cx);
            w.add_item_to_active_pane(Box::new(item3.clone()), None, true, window, cx);
        });
        let task = workspace.update_in(cx, |w, window, cx| {
            w.prepare_to_close(CloseIntent::CloseWindow, window, cx)
        });
        cx.executor().run_until_parked();
        cx.simulate_prompt_answer("Cancel"); // cancel save all
        cx.executor().run_until_parked();
        assert!(!cx.has_pending_prompt());
        assert!(!task.await.unwrap());
    }

    #[gpui::test]
    async fn test_multi_workspace_close_window_multiple_workspaces_cancel(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "one": "" })).await;

        let project_a = Project::test(fs.clone(), ["root".as_ref()], cx).await;
        let project_b = Project::test(fs, ["root".as_ref()], cx).await;
        let multi_workspace_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
        cx.run_until_parked();

        multi_workspace_handle
            .update(cx, |mw, _window, cx| {
                mw.open_sidebar(cx);
            })
            .unwrap();

        let workspace_a = multi_workspace_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let workspace_b = multi_workspace_handle
            .update(cx, |mw, window, cx| {
                mw.test_add_workspace(project_b, window, cx)
            })
            .unwrap();

        // Activate workspace A
        multi_workspace_handle
            .update(cx, |mw, window, cx| {
                mw.activate(workspace_a.clone(), None, window, cx);
            })
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace_handle.into(), cx);

        // Workspace A has a clean item
        let item_a = cx.new(TestItem::new);
        workspace_a.update_in(cx, |w, window, cx| {
            w.add_item_to_active_pane(Box::new(item_a.clone()), None, true, window, cx)
        });

        // Workspace B has a dirty item
        let item_b = cx.new(|cx| TestItem::new(cx).with_dirty(true));
        workspace_b.update_in(cx, |w, window, cx| {
            w.add_item_to_active_pane(Box::new(item_b.clone()), None, true, window, cx)
        });

        // Verify workspace A is active
        multi_workspace_handle
            .read_with(cx, |mw, _| {
                assert_eq!(mw.workspace(), &workspace_a);
            })
            .unwrap();

        // Dispatch CloseWindow — workspace A will pass, workspace B will prompt
        multi_workspace_handle
            .update(cx, |mw, window, cx| {
                mw.close_window(&CloseWindow, window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        // Workspace B should now be active since it has dirty items that need attention
        multi_workspace_handle
            .read_with(cx, |mw, _| {
                assert_eq!(
                    mw.workspace(),
                    &workspace_b,
                    "workspace B should be activated when it prompts"
                );
            })
            .unwrap();

        // User cancels the save prompt from workspace B
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();

        // Window should still exist because workspace B's close was cancelled
        assert!(
            multi_workspace_handle.update(cx, |_, _, _| ()).is_ok(),
            "window should still exist after cancelling one workspace's close"
        );
    }

    #[gpui::test]
    async fn test_remove_workspace_prompts_for_unsaved_changes(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "one": "" })).await;

        let project_a = Project::test(fs.clone(), ["root".as_ref()], cx).await;
        let project_b = Project::test(fs.clone(), ["root".as_ref()], cx).await;
        let multi_workspace_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
        cx.run_until_parked();

        multi_workspace_handle
            .update(cx, |mw, _window, cx| mw.open_sidebar(cx))
            .unwrap();

        let workspace_a = multi_workspace_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let workspace_b = multi_workspace_handle
            .update(cx, |mw, window, cx| {
                mw.test_add_workspace(project_b, window, cx)
            })
            .unwrap();

        // Activate workspace A.
        multi_workspace_handle
            .update(cx, |mw, window, cx| {
                mw.activate(workspace_a.clone(), None, window, cx);
            })
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace_handle.into(), cx);

        // Workspace B has a dirty item.
        let item_b = cx.new(|cx| TestItem::new(cx).with_dirty(true));
        workspace_b.update_in(cx, |w, window, cx| {
            w.add_item_to_active_pane(Box::new(item_b.clone()), None, true, window, cx)
        });

        // Try to remove workspace B. It should prompt because of the dirty item.
        let remove_task = multi_workspace_handle
            .update(cx, |mw, window, cx| {
                mw.remove(
                    [workspace_b.clone()],
                    RemovalIntent::CloseProject,
                    window,
                    cx,
                )
            })
            .unwrap();
        cx.run_until_parked();

        // The prompt should have activated workspace B.
        multi_workspace_handle
            .read_with(cx, |mw, _| {
                assert_eq!(
                    mw.workspace(),
                    &workspace_b,
                    "workspace B should be active while prompting"
                );
            })
            .unwrap();

        // Cancel the prompt — user stays on workspace B.
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        let removed = remove_task.await.unwrap();
        assert!(!removed, "removal should have been cancelled");

        multi_workspace_handle
            .read_with(cx, |mw, _cx| {
                assert_eq!(
                    mw.workspace(),
                    &workspace_b,
                    "user should stay on workspace B after cancelling"
                );
                assert_eq!(mw.workspaces().count(), 2, "both workspaces should remain");
            })
            .unwrap();

        // Try again. This time accept the prompt.
        let remove_task = multi_workspace_handle
            .update(cx, |mw, window, cx| {
                // First switch back to A.
                mw.activate(workspace_a.clone(), None, window, cx);
                mw.remove(
                    [workspace_b.clone()],
                    RemovalIntent::CloseProject,
                    window,
                    cx,
                )
            })
            .unwrap();
        cx.run_until_parked();

        // Accept the save prompt.
        cx.simulate_prompt_answer("Don't Save");
        cx.run_until_parked();
        let removed = remove_task.await.unwrap();
        assert!(removed, "removal should have succeeded");

        // Should be back on workspace A, and B should be gone.
        multi_workspace_handle
            .read_with(cx, |mw, _cx| {
                assert_eq!(
                    mw.workspace(),
                    &workspace_a,
                    "should be back on workspace A after removing B"
                );
                assert_eq!(mw.workspaces().count(), 1, "only workspace A should remain");
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_close_window_with_worktrees_hot_exits(cx: &mut TestAppContext) {
        init_test(cx);

        // Register TestItem as a serializable item
        cx.update(|cx| {
            register_serializable_item::<TestItem>(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "one": "" })).await;

        let project = Project::test(fs, ["root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        // When there are dirty untitled items, but they can serialize, then there is no prompt.
        let item1 = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_serialize(|| Some(Task::ready(Ok(()))))
        });
        let item2 = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
                .with_serialize(|| Some(Task::ready(Ok(()))))
        });
        workspace.update_in(cx, |w, window, cx| {
            w.add_item_to_active_pane(Box::new(item1.clone()), None, true, window, cx);
            w.add_item_to_active_pane(Box::new(item2.clone()), None, true, window, cx);
        });
        let task = workspace.update_in(cx, |w, window, cx| {
            w.prepare_to_close(CloseIntent::CloseWindow, window, cx)
        });
        assert!(task.await.unwrap());
    }

    // See https://github.com/zed-industries/zed/issues/55726.
    //
    // macOS only: on Linux/Windows, closing the last window sets
    // `save_last_workspace`, which preserves the session (same as `Quit`),
    // so hot-exit is safe there.
    #[cfg(target_os = "macos")]
    #[gpui::test]
    async fn test_close_window_without_worktrees_prompts(cx: &mut TestAppContext) {
        init_test(cx);

        cx.update(|cx| {
            register_serializable_item::<TestItem>(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_serialize(|| Some(Task::ready(Ok(()))))
        });
        workspace.update_in(cx, |w, window, cx| {
            w.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });

        let task = workspace.update_in(cx, |w, window, cx| {
            w.prepare_to_close(CloseIntent::CloseWindow, window, cx)
        });
        cx.executor().run_until_parked();

        assert!(
            cx.has_pending_prompt(),
            "closing a no-folder workspace with a dirty serializable item should prompt, \
             since the workspace will not be reachable after close"
        );
        cx.simulate_prompt_answer("Don't Save");
        cx.executor().run_until_parked();

        assert!(task.await.unwrap());
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    async fn test_cancelled_close_window_resets_removing(cx: &mut TestAppContext) {
        init_test(cx);

        cx.update(|cx| {
            register_serializable_item::<TestItem>(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_serialize(|| Some(Task::ready(Ok(()))))
        });
        workspace.update_in(cx, |w, window, cx| {
            w.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });

        multi_workspace.update_in(cx, |mw, window, cx| {
            mw.close_window(&CloseWindow, window, cx);
        });
        cx.executor().run_until_parked();

        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Cancel");
        cx.executor().run_until_parked();

        assert!(!workspace.read_with(cx, |workspace, _| workspace.removing));
        let remaining_windows = cx.update(|_window, cx| cx.windows().len());
        assert_eq!(remaining_windows, 1);
    }

    #[gpui::test]
    async fn test_failed_close_window_resets_removing(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_save_error("simulated save failure")
                .with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
        });
        workspace.update_in(cx, |w, window, cx| {
            w.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });

        multi_workspace.update_in(cx, |mw, window, cx| {
            mw.close_window(&CloseWindow, window, cx);
        });
        cx.executor().run_until_parked();

        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Save");
        cx.executor().run_until_parked();

        assert!(!workspace.read_with(cx, |workspace, _| workspace.removing));
        let remaining_windows = cx.update(|_window, cx| cx.windows().len());
        assert_eq!(remaining_windows, 1);
    }

    #[gpui::test]
    async fn test_quit_without_worktrees_hot_exits(cx: &mut TestAppContext) {
        init_test(cx);

        cx.update(|cx| {
            register_serializable_item::<TestItem>(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_serialize(|| Some(Task::ready(Ok(()))))
        });
        workspace.update_in(cx, |w, window, cx| {
            w.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });

        let task = workspace.update_in(cx, |w, window, cx| {
            w.prepare_to_close(CloseIntent::Quit, window, cx)
        });
        cx.executor().run_until_parked();

        assert!(
            !cx.has_pending_prompt(),
            "quitting should hot-exit silently; the session restore on next \
             launch will bring the dirty buffer back"
        );
        assert!(task.await.unwrap());
    }

    // See https://github.com/zed-industries/zed/issues/55726.
    #[gpui::test]
    async fn test_replace_window_without_worktrees_prompts(cx: &mut TestAppContext) {
        init_test(cx);

        cx.update(|cx| {
            register_serializable_item::<TestItem>(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_serialize(|| Some(Task::ready(Ok(()))))
        });
        workspace.update_in(cx, |w, window, cx| {
            w.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });

        let task = workspace.update_in(cx, |w, window, cx| {
            w.prepare_to_close(CloseIntent::ReplaceWindow, window, cx)
        });
        cx.executor().run_until_parked();

        assert!(
            cx.has_pending_prompt(),
            "replacing a workspace with a dirty serializable item should prompt, \
             since the workspace will be detached afterwards"
        );
        cx.simulate_prompt_answer("Don't Save");
        cx.executor().run_until_parked();

        assert!(task.await.unwrap());
    }

    #[gpui::test]
    async fn test_replace_window_with_worktrees_hot_exits(cx: &mut TestAppContext) {
        init_test(cx);

        cx.update(|cx| {
            register_serializable_item::<TestItem>(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "one": "" })).await;

        let project = Project::test(fs, ["root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_serialize(|| Some(Task::ready(Ok(()))))
        });
        workspace.update_in(cx, |w, window, cx| {
            w.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });

        let task = workspace.update_in(cx, |w, window, cx| {
            w.prepare_to_close(CloseIntent::ReplaceWindow, window, cx)
        });
        cx.executor().run_until_parked();

        assert!(
            !cx.has_pending_prompt(),
            "replacing a workspace with folder paths should hot-exit silently; \
             the buffer is recoverable by reopening the project"
        );
        assert!(task.await.unwrap());
    }

    #[gpui::test]
    async fn test_close_window_with_failing_serialize_prompts(cx: &mut TestAppContext) {
        init_test(cx);

        cx.update(|cx| {
            register_serializable_item::<TestItem>(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let item = cx.new(|cx| {
            TestItem::new(cx).with_dirty(true).with_serialize(|| {
                Some(Task::ready(Err(anyhow::anyhow!(
                    "FOREIGN KEY constraint failed"
                ))))
            })
        });
        workspace.update_in(cx, |w, window, cx| {
            w.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });

        let task = workspace.update_in(cx, |w, window, cx| {
            w.prepare_to_close(CloseIntent::CloseWindow, window, cx)
        });
        cx.executor().run_until_parked();

        // The failing serialization must not short-circuit the close; a
        // save/discard prompt must be shown for the dirty scratch item.
        assert!(
            cx.has_pending_prompt(),
            "a save/discard prompt should be shown for the dirty scratch item \
             when its serialization fails"
        );
        cx.simulate_prompt_answer("Don't Save");
        cx.executor().run_until_parked();

        // Preparing to close succeeds, even though serialization failed.
        assert!(task.await.unwrap());
    }

    #[gpui::test]
    async fn test_close_pane_items(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let item1 = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_project_items(&[dirty_project_item(1, "1.txt", cx)])
        });
        let item2 = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_conflict(true)
                .with_project_items(&[dirty_project_item(2, "2.txt", cx)])
        });
        let item3 = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_conflict(true)
                .with_project_items(&[dirty_project_item(3, "3.txt", cx)])
        });
        let item4 = cx.new(|cx| {
            TestItem::new(cx).with_dirty(true).with_project_items(&[{
                let project_item = TestProjectItem::new_untitled(cx);
                project_item.update(cx, |project_item, _| project_item.is_dirty = true);
                project_item
            }])
        });
        let pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item1.clone()), None, true, window, cx);
            workspace.add_item_to_active_pane(Box::new(item2.clone()), None, true, window, cx);
            workspace.add_item_to_active_pane(Box::new(item3.clone()), None, true, window, cx);
            workspace.add_item_to_active_pane(Box::new(item4.clone()), None, true, window, cx);
            workspace.active_pane().clone()
        });

        let close_items = pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(1, true, true, window, cx);
            assert_eq!(pane.active_item().unwrap().item_id(), item2.item_id());
            let item1_id = item1.item_id();
            let item3_id = item3.item_id();
            let item4_id = item4.item_id();
            pane.close_items(window, cx, SaveIntent::Close, &move |id| {
                [item1_id, item3_id, item4_id].contains(&id)
            })
        });
        cx.executor().run_until_parked();

        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Save all");

        cx.executor().run_until_parked();

        // Item 1 is saved. There's a prompt to save item 3.
        pane.update(cx, |pane, cx| {
            assert_eq!(item1.read(cx).save_count, 1);
            assert_eq!(item1.read(cx).save_as_count, 0);
            assert_eq!(item1.read(cx).reload_count, 0);
            assert_eq!(pane.items_len(), 3);
            assert_eq!(pane.active_item().unwrap().item_id(), item3.item_id());
        });
        assert!(cx.has_pending_prompt());

        // Cancel saving item 3.
        cx.simulate_prompt_answer("Discard Edits");
        cx.executor().run_until_parked();

        // Item 3 is reloaded. There's a prompt to save item 4.
        pane.update(cx, |pane, cx| {
            assert_eq!(item3.read(cx).save_count, 0);
            assert_eq!(item3.read(cx).save_as_count, 0);
            assert_eq!(item3.read(cx).reload_count, 1);
            assert_eq!(pane.items_len(), 2);
            assert_eq!(pane.active_item().unwrap().item_id(), item4.item_id());
        });

        // There's a prompt for a path for item 4.
        cx.simulate_new_path_selection(|_| Some(Default::default()));
        close_items.await.unwrap();

        // The requested items are closed.
        pane.update(cx, |pane, cx| {
            assert_eq!(item4.read(cx).save_count, 1);
            assert_eq!(item4.read(cx).save_as_count, 1);
            assert_eq!(item4.read(cx).reload_count, 0);
            assert_eq!(pane.items_len(), 1);
            assert_eq!(pane.active_item().unwrap().item_id(), item2.item_id());
        });
    }

    #[gpui::test]
    async fn test_prompting_to_save_only_on_last_item_for_entry(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        // Create several workspace items with single project entries, and two
        // workspace items with multiple project entries.
        let single_entry_items = (0..=4)
            .map(|project_entry_id| {
                cx.new(|cx| {
                    TestItem::new(cx)
                        .with_dirty(true)
                        .with_project_items(&[dirty_project_item(
                            project_entry_id,
                            &format!("{project_entry_id}.txt"),
                            cx,
                        )])
                })
            })
            .collect::<Vec<_>>();
        let item_2_3 = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_buffer_kind(ItemBufferKind::Multibuffer)
                .with_project_items(&[
                    single_entry_items[2].read(cx).project_items[0].clone(),
                    single_entry_items[3].read(cx).project_items[0].clone(),
                ])
        });
        let item_3_4 = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_buffer_kind(ItemBufferKind::Multibuffer)
                .with_project_items(&[
                    single_entry_items[3].read(cx).project_items[0].clone(),
                    single_entry_items[4].read(cx).project_items[0].clone(),
                ])
        });

        // Create two panes that contain the following project entries:
        //   left pane:
        //     multi-entry items:   (2, 3)
        //     single-entry items:  0, 2, 3, 4
        //   right pane:
        //     single-entry items:  4, 1
        //     multi-entry items:   (3, 4)
        let (left_pane, right_pane) = workspace.update_in(cx, |workspace, window, cx| {
            let left_pane = workspace.active_pane().clone();
            workspace.add_item_to_active_pane(Box::new(item_2_3.clone()), None, true, window, cx);
            workspace.add_item_to_active_pane(
                single_entry_items[0].boxed_clone(),
                None,
                true,
                window,
                cx,
            );
            workspace.add_item_to_active_pane(
                single_entry_items[2].boxed_clone(),
                None,
                true,
                window,
                cx,
            );
            workspace.add_item_to_active_pane(
                single_entry_items[3].boxed_clone(),
                None,
                true,
                window,
                cx,
            );
            workspace.add_item_to_active_pane(
                single_entry_items[4].boxed_clone(),
                None,
                true,
                window,
                cx,
            );

            let right_pane =
                workspace.split_and_clone(left_pane.clone(), SplitDirection::Right, window, cx);

            let boxed_clone = single_entry_items[1].boxed_clone();
            let right_pane = window.spawn(cx, async move |cx| {
                right_pane.await.inspect(|right_pane| {
                    right_pane
                        .update_in(cx, |pane, window, cx| {
                            pane.add_item(boxed_clone, true, true, None, window, cx);
                            pane.add_item(Box::new(item_3_4.clone()), true, true, None, window, cx);
                        })
                        .unwrap();
                })
            });

            (left_pane, right_pane)
        });
        let right_pane = right_pane.await.unwrap();
        cx.focus(&right_pane);

        let close = right_pane.update_in(cx, |pane, window, cx| {
            pane.close_all_items(&CloseAllItems::default(), window, cx)
                .unwrap()
        });
        cx.executor().run_until_parked();

        let msg = cx.pending_prompt().unwrap().0;
        assert!(msg.contains("1.txt"));
        assert!(!msg.contains("2.txt"));
        assert!(!msg.contains("3.txt"));
        assert!(!msg.contains("4.txt"));

        // With best-effort close, cancelling item 1 keeps it open but items 4
        // and (3,4) still close since their entries exist in left pane.
        cx.simulate_prompt_answer("Cancel");
        close.await;

        right_pane.read_with(cx, |pane, _| {
            assert_eq!(pane.items_len(), 1);
        });

        // Remove item 3 from left pane, making (2,3) the only item with entry 3.
        left_pane
            .update_in(cx, |left_pane, window, cx| {
                left_pane.close_item_by_id(
                    single_entry_items[3].entity_id(),
                    SaveIntent::Skip,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();

        let close = left_pane.update_in(cx, |pane, window, cx| {
            pane.close_all_items(&CloseAllItems::default(), window, cx)
                .unwrap()
        });
        cx.executor().run_until_parked();

        let details = cx.pending_prompt().unwrap().1;
        assert!(details.contains("0.txt"));
        assert!(details.contains("3.txt"));
        assert!(details.contains("4.txt"));
        // Ideally 2.txt wouldn't appear since entry 2 still exists in item 2.
        // But we can only save whole items, so saving (2,3) for entry 3 includes 2.
        // assert!(!details.contains("2.txt"));

        cx.simulate_prompt_answer("Save all");
        cx.executor().run_until_parked();
        close.await;

        left_pane.read_with(cx, |pane, _| {
            assert_eq!(pane.items_len(), 0);
        });
    }

    #[gpui::test]
    async fn test_autosave(cx: &mut gpui::TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
        });
        let item_id = item.entity_id();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });

        // Autosave on window change.
        item.update(cx, |item, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.autosave = Some(AutosaveSetting::OnWindowChange);
                })
            });
            item.is_dirty = true;
        });

        // Deactivating the window saves the file.
        cx.deactivate_window();
        item.read_with(cx, |item, _| assert_eq!(item.save_count, 1));

        // Re-activating the window doesn't save the file.
        cx.update(|window, _| window.activate_window());
        cx.executor().run_until_parked();
        item.read_with(cx, |item, _| assert_eq!(item.save_count, 1));

        // Autosave on focus change.
        item.update_in(cx, |item, window, cx| {
            cx.focus_self(window);
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.autosave = Some(AutosaveSetting::OnFocusChange);
                })
            });
            item.is_dirty = true;
        });
        // Focus leaving the item (via window deactivation) saves the file.
        // Deferred autosaves are flushed when focus lands elsewhere (pane, panel)
        // or when the window is deactivated.
        cx.deactivate_window();
        cx.executor().run_until_parked();
        item.read_with(cx, |item, _| assert_eq!(item.save_count, 2));
        cx.update(|window, _| window.activate_window());

        // Deactivating the window still saves the file.
        item.update_in(cx, |item, window, cx| {
            cx.focus_self(window);
            item.is_dirty = true;
        });
        cx.deactivate_window();
        item.update(cx, |item, _| assert_eq!(item.save_count, 3));

        // Autosave after delay.
        item.update(cx, |item, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.autosave = Some(AutosaveSetting::AfterDelay {
                        milliseconds: 500.into(),
                    });
                })
            });
            item.is_dirty = true;
            cx.emit(ItemEvent::Edit);
        });

        // Delay hasn't fully expired, so the file is still dirty and unsaved.
        cx.executor().advance_clock(Duration::from_millis(250));
        item.read_with(cx, |item, _| assert_eq!(item.save_count, 3));

        // After delay expires, the file is saved.
        cx.executor().advance_clock(Duration::from_millis(250));
        item.read_with(cx, |item, _| assert_eq!(item.save_count, 4));

        // Autosave after delay, should save earlier than delay if tab is closed
        item.update(cx, |item, cx| {
            item.is_dirty = true;
            cx.emit(ItemEvent::Edit);
        });
        cx.executor().advance_clock(Duration::from_millis(250));
        item.read_with(cx, |item, _| assert_eq!(item.save_count, 4));

        // // Ensure auto save with delay saves the item on close, even if the timer hasn't yet run out.
        pane.update_in(cx, |pane, window, cx| {
            pane.close_items(window, cx, SaveIntent::Close, &move |id| id == item_id)
        })
        .await
        .unwrap();
        assert!(!cx.has_pending_prompt());
        item.read_with(cx, |item, _| assert_eq!(item.save_count, 5));

        // Add the item again, ensuring autosave is prevented if the underlying file has been deleted.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });
        item.update_in(cx, |item, _window, cx| {
            item.is_dirty = true;
            for project_item in &mut item.project_items {
                project_item.update(cx, |project_item, _| project_item.is_dirty = true);
            }
        });
        cx.run_until_parked();
        item.read_with(cx, |item, _| assert_eq!(item.save_count, 5));

        // Autosave on focus change, ensuring closing the tab counts as such.
        item.update(cx, |item, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.autosave = Some(AutosaveSetting::OnFocusChange);
                })
            });
            item.is_dirty = true;
            for project_item in &mut item.project_items {
                project_item.update(cx, |project_item, _| project_item.is_dirty = true);
            }
        });

        pane.update_in(cx, |pane, window, cx| {
            pane.close_items(window, cx, SaveIntent::Close, &move |id| id == item_id)
        })
        .await
        .unwrap();
        assert!(!cx.has_pending_prompt());
        item.read_with(cx, |item, _| assert_eq!(item.save_count, 6));

        // Add the item again, ensuring autosave is prevented if the underlying file has been deleted.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });
        item.update_in(cx, |item, window, cx| {
            item.project_items[0].update(cx, |item, _| {
                item.entry_id = None;
            });
            item.is_dirty = true;
            window.blur(cx);
        });
        cx.run_until_parked();
        item.read_with(cx, |item, _| assert_eq!(item.save_count, 6));

        // Ensure autosave is prevented for deleted files also when closing the buffer.
        let _close_items = pane.update_in(cx, |pane, window, cx| {
            pane.close_items(window, cx, SaveIntent::Close, &move |id| id == item_id)
        });
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        item.read_with(cx, |item, _| assert_eq!(item.save_count, 6));
    }

    #[gpui::test]
    async fn test_autosave_on_focus_change_in_multibuffer(cx: &mut gpui::TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        // Create a multibuffer-like item with two child focus handles,
        // simulating individual buffer editors within a multibuffer.
        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
                .with_child_focus_handles(2, cx)
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });

        // Set autosave to OnFocusChange and focus the first child handle,
        // simulating the user's cursor being inside one of the multibuffer's excerpts.
        item.update_in(cx, |item, window, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.autosave = Some(AutosaveSetting::OnFocusChange);
                })
            });
            item.is_dirty = true;
            window.focus(&item.child_focus_handles[0], cx);
        });
        cx.executor().run_until_parked();
        item.read_with(cx, |item, _| assert_eq!(item.save_count, 0));

        // Moving focus from one child to another within the same item should
        // NOT trigger autosave — focus is still within the item's focus hierarchy.
        item.update_in(cx, |item, window, cx| {
            window.focus(&item.child_focus_handles[1], cx);
        });
        cx.executor().run_until_parked();
        item.read_with(cx, |item, _| {
            assert_eq!(
                item.save_count, 0,
                "Switching focus between children within the same item should not autosave"
            );
        });

        // Focus leaving the item saves the file. This is the core regression scenario:
        // with `on_blur`, this would NOT trigger because `on_blur` only fires when
        // the item's own focus handle is the leaf that lost focus. In a multibuffer,
        // the leaf is always a child focus handle, so `on_blur` never detected
        // focus leaving the item.
        //
        // With deferred saves, the save happens when focus lands on a pane/panel or
        // the window deactivates.
        cx.deactivate_window();
        cx.executor().run_until_parked();
        item.read_with(cx, |item, _| {
            assert_eq!(
                item.save_count, 1,
                "Window deactivation should trigger autosave when focus was on a child of the item"
            );
        });
        cx.update(|window, _| window.activate_window());

        // Deactivating the window should also trigger autosave when a child of
        // the multibuffer item currently owns focus.
        item.update_in(cx, |item, window, cx| {
            item.is_dirty = true;
            window.focus(&item.child_focus_handles[0], cx);
        });
        cx.executor().run_until_parked();
        item.read_with(cx, |item, _| assert_eq!(item.save_count, 1));

        cx.deactivate_window();
        item.read_with(cx, |item, _| {
            assert_eq!(
                item.save_count, 2,
                "Deactivating window should trigger autosave when focus was on a child"
            );
        });
    }

    #[gpui::test]
    async fn test_autosave_deferred_for_modals(cx: &mut gpui::TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });

        item.update_in(cx, |item, window, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.autosave = Some(AutosaveSetting::OnFocusChange);
                })
            });
            item.is_dirty = true;
            cx.focus_self(window);
        });
        cx.executor().run_until_parked();

        // Opening a modal moves focus away from the item, but autosave should be
        // deferred until focus lands on a pane or panel (not saved immediately).
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, TestModal::new);
        });
        cx.executor().run_until_parked();
        item.read_with(cx, |item, _| {
            assert_eq!(
                item.save_count, 0,
                "Opening a modal should NOT immediately trigger autosave"
            );
        });

        // If focus returns to the same item (modal dismissed), the deferred save
        // should be skipped.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.modal_layer.update(cx, |modal, cx| {
                modal.hide_modal(window, cx);
            });
        });
        cx.executor().run_until_parked();
        item.read_with(cx, |item, _| {
            assert_eq!(
                item.save_count, 0,
                "Returning focus to the same item should skip deferred save"
            );
        });

        // Open modal again with a dirty item.
        item.update_in(cx, |item, window, cx| {
            item.is_dirty = true;
            cx.focus_self(window);
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, TestModal::new);
        });
        cx.executor().run_until_parked();
        item.read_with(cx, |item, _| {
            assert_eq!(item.save_count, 0, "Modal open should not trigger save");
        });

        // Window deactivation should flush deferred saves.
        cx.deactivate_window();
        cx.executor().run_until_parked();
        item.read_with(cx, |item, _| {
            assert_eq!(
                item.save_count, 1,
                "Window deactivation should flush deferred saves"
            );
        });
    }

    #[gpui::test]
    async fn test_autosave_deferred_until_pane_focus(cx: &mut gpui::TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let item1 = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
        });
        let item2 = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(2, "2.txt", cx)])
        });

        let pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item1.clone()), None, false, window, cx);
            workspace.add_item_to_active_pane(Box::new(item2.clone()), None, false, window, cx);
            workspace.active_pane().clone()
        });
        // Ensure added_to_pane is called for both items (sets up focus handlers)
        cx.executor().run_until_parked();

        // Activate item1 (at index 0) and focus it.
        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(0, true, true, window, cx);
        });
        cx.executor().run_until_parked();

        // Set up OnFocusChange autosave and make item1 dirty.
        item1.update(cx, |item, cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.workspace.autosave = Some(AutosaveSetting::OnFocusChange);
                })
            });
            item.is_dirty = true;
        });
        cx.executor().run_until_parked();

        // Activate item2 via the pane - this should trigger autosave of item1.
        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(1, true, true, window, cx);
        });
        cx.executor().run_until_parked();

        item1.read_with(cx, |item, _| {
            assert_eq!(
                item.save_count, 1,
                "Switching to another item should trigger deferred save of the previous item"
            );
        });
    }

    #[gpui::test]
    async fn test_pane_navigation(cx: &mut gpui::TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
        });
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let toolbar = pane.read_with(cx, |pane, _| pane.toolbar().clone());
        let toolbar_notify_count = Rc::new(RefCell::new(0));

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
            let toolbar_notification_count = toolbar_notify_count.clone();
            cx.observe_in(&toolbar, window, move |_, _, _, _| {
                *toolbar_notification_count.borrow_mut() += 1
            })
            .detach();
        });

        pane.read_with(cx, |pane, _| {
            assert!(!pane.can_navigate_backward());
            assert!(!pane.can_navigate_forward());
        });

        item.update_in(cx, |item, _, cx| {
            item.set_state("one".to_string(), cx);
        });

        // Toolbar must be notified to re-render the navigation buttons
        assert_eq!(*toolbar_notify_count.borrow(), 1);

        pane.read_with(cx, |pane, _| {
            assert!(pane.can_navigate_backward());
            assert!(!pane.can_navigate_forward());
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.go_back(pane.downgrade(), window, cx)
            })
            .await
            .unwrap();

        assert_eq!(*toolbar_notify_count.borrow(), 2);
        pane.read_with(cx, |pane, _| {
            assert!(!pane.can_navigate_backward());
            assert!(pane.can_navigate_forward());
        });
    }

    /// Tests that the navigation history deduplicates entries for the same item.
    ///
    /// When navigating back and forth between items (e.g., A -> B -> A -> B -> A -> B -> C),
    /// the navigation history deduplicates by keeping only the most recent visit to each item,
    /// resulting in [A, B, C] instead of [A, B, A, B, A, B, C]. This ensures that Go Back (Ctrl-O)
    /// navigates through unique items efficiently: C -> B -> A, rather than bouncing between
    /// repeated entries: C -> B -> A -> B -> A -> B -> A.
    ///
    /// This behavior prevents the navigation history from growing unnecessarily large and provides
    /// a better user experience by eliminating redundant navigation steps when jumping between files.
    #[gpui::test]
    async fn test_navigation_history_deduplication(cx: &mut gpui::TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let item_a = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "a.txt", cx)])
        });
        let item_b = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(2, "b.txt", cx)])
        });
        let item_c = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(3, "c.txt", cx)])
        });

        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item_a.clone()), None, true, window, cx);
            workspace.add_item_to_active_pane(Box::new(item_b.clone()), None, true, window, cx);
            workspace.add_item_to_active_pane(Box::new(item_c.clone()), None, true, window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&item_a, false, false, window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&item_b, false, false, window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&item_a, false, false, window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&item_b, false, false, window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&item_a, false, false, window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&item_b, false, false, window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&item_c, false, false, window, cx);
        });
        cx.run_until_parked();

        let backward_count = pane.read_with(cx, |pane, cx| {
            let mut count = 0;
            pane.nav_history().for_each_entry(cx, &mut |_, _| {
                count += 1;
            });
            count
        });
        assert!(
            backward_count <= 4,
            "Should have at most 4 entries, got {}",
            backward_count
        );

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.go_back(pane.downgrade(), window, cx)
            })
            .await
            .unwrap();

        let active_item = workspace.read_with(cx, |workspace, cx| {
            workspace.active_item(cx).unwrap().item_id()
        });
        assert_eq!(
            active_item,
            item_b.entity_id(),
            "After first go_back, should be at item B"
        );

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.go_back(pane.downgrade(), window, cx)
            })
            .await
            .unwrap();

        let active_item = workspace.read_with(cx, |workspace, cx| {
            workspace.active_item(cx).unwrap().item_id()
        });
        assert_eq!(
            active_item,
            item_a.entity_id(),
            "After second go_back, should be at item A"
        );

        pane.read_with(cx, |pane, _| {
            assert!(pane.can_navigate_forward(), "Should be able to go forward");
        });
    }

    #[gpui::test]
    async fn test_clear_navigation_history_clears_persisted_recent_paths(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/src"), json!({ "a.txt": "" })).await;
        let project = Project::test(fs, [path!("/src").as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        workspace.update(cx, |workspace, cx| {
            workspace
                .persisted_recent_navigation_history
                .push(PathBuf::from(path!("/src/a.txt")));
            workspace.last_active_project_path = Some(ProjectPath {
                worktree_id: WorktreeId::from_usize(1),
                path: rel_path("a.txt").into(),
            });
            assert_eq!(workspace.recent_navigation_history(None, cx).len(), 1);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.clear_navigation_history(window, cx);
            assert!(workspace.persisted_recent_navigation_history.is_empty());
            assert!(workspace.last_active_project_path.is_none());
            assert!(workspace.recent_navigation_history(None, cx).is_empty());
        });
    }

    #[gpui::test]
    async fn test_activate_last_pane(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        workspace.update_in(cx, |workspace, window, cx| {
            let first_item = cx.new(|cx| {
                TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
            });
            workspace.add_item_to_active_pane(Box::new(first_item), None, true, window, cx);
            workspace.split_pane(
                workspace.active_pane().clone(),
                SplitDirection::Right,
                window,
                cx,
            );
            workspace.split_pane(
                workspace.active_pane().clone(),
                SplitDirection::Right,
                window,
                cx,
            );
        });

        let (first_pane_id, target_last_pane_id) = workspace.update(cx, |workspace, _cx| {
            let panes = workspace.center.panes();
            assert!(panes.len() >= 2);
            (
                panes.first().expect("at least one pane").entity_id(),
                panes.last().expect("at least one pane").entity_id(),
            )
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_pane_at_index(&ActivatePane(0), window, cx);
        });
        workspace.update(cx, |workspace, _| {
            assert_eq!(workspace.active_pane().entity_id(), first_pane_id);
            assert_ne!(workspace.active_pane().entity_id(), target_last_pane_id);
        });

        cx.dispatch_action(ActivateLastPane);

        workspace.update(cx, |workspace, _| {
            assert_eq!(workspace.active_pane().entity_id(), target_last_pane_id);
        });
    }

    #[gpui::test]
    async fn test_reset_pane_sizes(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        // A horizontal split of three panes whose last child is itself a vertical
        // split, so equalizing has to recurse into the nested axis.
        workspace.update_in(cx, |workspace, window, cx| {
            let item = cx.new(|cx| {
                TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
            });
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
            workspace.split_pane(
                workspace.active_pane().clone(),
                SplitDirection::Right,
                window,
                cx,
            );
            workspace.split_pane(
                workspace.active_pane().clone(),
                SplitDirection::Right,
                window,
                cx,
            );
            workspace.split_pane(
                workspace.active_pane().clone(),
                SplitDirection::Down,
                window,
                cx,
            );
        });

        let nested_axis = |workspace: &Workspace| {
            let Member::Axis(top) = &workspace.center.root else {
                panic!("expected the center to be a split axis");
            };
            let nested = top
                .members
                .iter()
                .find_map(|member| match member {
                    Member::Axis(axis) => Some(axis.clone()),
                    Member::Pane(_) => None,
                })
                .expect("expected a nested split axis");
            (top.clone(), nested)
        };

        // Skew every axis away from uniform sizes.
        workspace.update(cx, |workspace, _| {
            let (top, nested) = nested_axis(workspace);
            *top.flexes.lock() = vec![1.6, 0.7, 0.7];
            *nested.flexes.lock() = vec![1.3, 0.7];
        });

        cx.run_until_parked();
        cx.dispatch_action(ResetPaneSizes);

        workspace.update(cx, |workspace, _| {
            let (top, nested) = nested_axis(workspace);
            assert_eq!(*top.flexes.lock(), vec![1.0; top.members.len()]);
            assert_eq!(*nested.flexes.lock(), vec![1.0; nested.members.len()]);
        });
    }

    #[gpui::test]
    async fn test_toggle_docks_and_panels(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);

            workspace
                .right_dock()
                .update(cx, |right_dock, cx| right_dock.set_open(true, window, cx));

            panel
        });

        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        pane.update_in(cx, |pane, window, cx| {
            let item = cx.new(TestItem::new);
            pane.add_item(Box::new(item), true, true, None, window, cx);
        });

        // Transfer focus from center to panel
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert!(!panel.is_zoomed(window, cx));
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        // Transfer focus from panel to center
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert!(!panel.is_zoomed(window, cx));
            assert!(!panel.read(cx).focus_handle(cx).contains_focused(window, cx));
            assert!(pane.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        // Close the dock
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_dock(DockPosition::Right, window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(!workspace.right_dock().read(cx).is_open());
            assert!(!panel.is_zoomed(window, cx));
            assert!(!panel.read(cx).focus_handle(cx).contains_focused(window, cx));
            assert!(pane.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        // Open the dock
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_dock(DockPosition::Right, window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert!(!panel.is_zoomed(window, cx));
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        // Focus and zoom panel
        panel.update_in(cx, |panel, window, cx| {
            cx.focus_self(window);
            panel.set_zoomed(true, window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert!(panel.is_zoomed(window, cx));
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        // Transfer focus to the center closes the dock
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(!workspace.right_dock().read(cx).is_open());
            assert!(panel.is_zoomed(window, cx));
            assert!(!panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        // Transferring focus back to the panel keeps it zoomed
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert!(panel.is_zoomed(window, cx));
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        // Close the dock while it is zoomed
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_dock(DockPosition::Right, window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(!workspace.right_dock().read(cx).is_open());
            assert!(panel.is_zoomed(window, cx));
            assert!(workspace.zoomed.is_none());
            assert!(!panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        // Opening the dock, when it's zoomed, retains focus
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_dock(DockPosition::Right, window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert!(panel.is_zoomed(window, cx));
            assert!(workspace.zoomed.is_some());
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        // Unzoom and close the panel, zoom the active pane.
        panel.update_in(cx, |panel, window, cx| panel.set_zoomed(false, window, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_dock(DockPosition::Right, window, cx)
        });
        pane.update_in(cx, |pane, window, cx| {
            pane.toggle_zoom(&Default::default(), window, cx)
        });

        // Opening a dock unzooms the pane.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_dock(DockPosition::Right, window, cx)
        });
        workspace.update_in(cx, |workspace, window, cx| {
            let pane = pane.read(cx);
            assert!(!pane.is_zoomed());
            assert!(!pane.focus_handle(cx).is_focused(window));
            assert!(workspace.right_dock().read(cx).is_open());
            assert!(workspace.zoomed.is_none());
        });
    }

    #[gpui::test]
    async fn test_panel_activation_and_region_navigation_focus_activation_handle(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel =
                cx.new(|cx| TestPanel::new_with_activation_child(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        let activation_focus_handle = workspace.update_in(cx, |_workspace, window, cx| {
            let activation_focus_handle = panel
                .read(cx)
                .activation_focus_handle
                .clone()
                .expect("test panel should have an activation child");
            assert!(activation_focus_handle.is_focused(window));
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
            activation_focus_handle
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.active_pane().focus_handle(cx).focus(window, cx);
            workspace.move_part_focus(true, window, cx);
        });
        workspace.update_in(cx, |_workspace, window, _cx| {
            assert!(activation_focus_handle.is_focused(window));
        });
    }

    #[gpui::test]
    async fn test_close_panel_on_toggle(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        pane.update_in(cx, |pane, window, cx| {
            let item = cx.new(TestItem::new);
            pane.add_item(Box::new(item), true, true, None, window, cx);
        });

        // Enable close_panel_on_toggle
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.close_panel_on_toggle = Some(true);
            });
        });

        // Panel starts closed. Toggling should open and focus it.
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(!workspace.right_dock().read(cx).is_open());
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.right_dock().read(cx).is_open(),
                "Dock should be open after toggling from center"
            );
            assert!(
                panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "Panel should be focused after toggling from center"
            );
        });

        // Panel is open and focused. Toggling should close the panel and
        // return focus to the center.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                !workspace.right_dock().read(cx).is_open(),
                "Dock should be closed after toggling from focused panel"
            );
            assert!(
                !panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "Panel should not be focused after toggling from focused panel"
            );
        });

        // Open the dock and focus something else so the panel is open but not
        // focused. Toggling should focus the panel (not close it).
        workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .right_dock()
                .update(cx, |dock, cx| dock.set_open(true, window, cx));
            window.focus(&pane.read(cx).focus_handle(cx), cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert!(!panel.read(cx).focus_handle(cx).contains_focused(window, cx));
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.right_dock().read(cx).is_open(),
                "Dock should remain open when toggling focuses an open-but-unfocused panel"
            );
            assert!(
                panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "Panel should be focused after toggling an open-but-unfocused panel"
            );
        });

        // Now disable the setting and verify the original behavior: toggling
        // from a focused panel moves focus to center but leaves the dock open.
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.close_panel_on_toggle = Some(false);
            });
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.right_dock().read(cx).is_open(),
                "Dock should remain open when setting is disabled"
            );
            assert!(
                !panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "Panel should not be focused after toggling with setting disabled"
            );
        });
    }

    #[gpui::test]
    async fn test_pane_zoom_in_out(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let pane = workspace.update_in(cx, |workspace, _window, _cx| {
            workspace.active_pane().clone()
        });

        // Add an item to the pane so it can be zoomed
        workspace.update_in(cx, |workspace, window, cx| {
            let item = cx.new(TestItem::new);
            workspace.add_item(pane.clone(), Box::new(item), None, true, true, window, cx);
        });

        // Initially not zoomed
        workspace.update_in(cx, |workspace, _window, cx| {
            assert!(!pane.read(cx).is_zoomed(), "Pane starts unzoomed");
            assert!(
                workspace.zoomed.is_none(),
                "Workspace should track no zoomed pane"
            );
            assert!(pane.read(cx).items_len() > 0, "Pane should have items");
        });

        // Zoom In
        pane.update_in(cx, |pane, window, cx| {
            pane.zoom_in(&crate::ZoomIn, window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                pane.read(cx).is_zoomed(),
                "Pane should be zoomed after ZoomIn"
            );
            assert!(
                workspace.zoomed.is_some(),
                "Workspace should track the zoomed pane"
            );
            assert!(
                pane.read(cx).focus_handle(cx).contains_focused(window, cx),
                "ZoomIn should focus the pane"
            );
        });

        // Zoom In again is a no-op
        pane.update_in(cx, |pane, window, cx| {
            pane.zoom_in(&crate::ZoomIn, window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(pane.read(cx).is_zoomed(), "Second ZoomIn keeps pane zoomed");
            assert!(
                workspace.zoomed.is_some(),
                "Workspace still tracks zoomed pane"
            );
            assert!(
                pane.read(cx).focus_handle(cx).contains_focused(window, cx),
                "Pane remains focused after repeated ZoomIn"
            );
        });

        // Zoom Out
        pane.update_in(cx, |pane, window, cx| {
            pane.zoom_out(&crate::ZoomOut, window, cx);
        });

        workspace.update_in(cx, |workspace, _window, cx| {
            assert!(
                !pane.read(cx).is_zoomed(),
                "Pane should unzoom after ZoomOut"
            );
            assert!(
                workspace.zoomed.is_none(),
                "Workspace clears zoom tracking after ZoomOut"
            );
        });

        // Zoom Out again is a no-op
        pane.update_in(cx, |pane, window, cx| {
            pane.zoom_out(&crate::ZoomOut, window, cx);
        });

        workspace.update_in(cx, |workspace, _window, cx| {
            assert!(
                !pane.read(cx).is_zoomed(),
                "Second ZoomOut keeps pane unzoomed"
            );
            assert!(
                workspace.zoomed.is_none(),
                "Workspace remains without zoomed pane"
            );
        });
    }

    #[gpui::test]
    async fn test_toggle_editor_zoom(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let pane_a = workspace.update_in(cx, |workspace, _window, _cx| {
            workspace.active_pane().clone()
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let item = cx.new(TestItem::new);
            workspace.add_item(pane_a.clone(), Box::new(item), None, true, true, window, cx);
        });

        let pane_b = split_pane(cx, &workspace);
        workspace.update_in(cx, |workspace, window, cx| {
            let item = cx.new(TestItem::new);
            workspace.add_item(pane_b.clone(), Box::new(item), None, true, true, window, cx);
        });

        // Toggle editor zoom maximizes the active pane
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_editor_zoom(&ToggleEditorZoom, window, cx);
            assert!(workspace.is_pane_maximized());
            assert_eq!(
                workspace.maximized_pane.as_ref().and_then(|w| w.upgrade()),
                Some(pane_b.clone()),
            );
        });

        // Toggle again un-maximizes
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_editor_zoom(&ToggleEditorZoom, window, cx);
            assert!(!workspace.is_pane_maximized());
        });

        // Toggle editor zoom while zoomed: should unzoom then maximize
        pane_b.update_in(cx, |pane, window, cx| {
            pane.zoom_in(&ZoomIn, window, cx);
        });
        workspace.update_in(cx, |_workspace, _window, cx| {
            assert!(pane_b.read(cx).is_zoomed());
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_editor_zoom(&ToggleEditorZoom, window, cx);
            assert!(!pane_b.read(cx).is_zoomed());
            assert!(workspace.zoomed.is_none());
            assert!(workspace.is_pane_maximized());
        });

        // Un-maximize for next test
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_editor_zoom(&ToggleEditorZoom, window, cx);
        });

        // Maximized pane cleared when it is removed
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_editor_zoom(&ToggleEditorZoom, window, cx);
            assert!(workspace.is_pane_maximized());
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.remove_pane(pane_b.clone(), None, window, cx);
            assert!(!workspace.is_pane_maximized());
        });
    }

    #[gpui::test]
    async fn test_toggle_all_docks(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            // Open two docks
            let left_dock = workspace.dock_at_position(DockPosition::Left);
            let right_dock = workspace.dock_at_position(DockPosition::Right);

            left_dock.update(cx, |dock, cx| dock.set_open(true, window, cx));
            right_dock.update(cx, |dock, cx| dock.set_open(true, window, cx));

            assert!(left_dock.read(cx).is_open());
            assert!(right_dock.read(cx).is_open());
        });

        workspace.update_in(cx, |workspace, window, cx| {
            // Toggle all docks - should close both
            workspace.toggle_all_docks(&ToggleAllDocks, window, cx);

            let left_dock = workspace.dock_at_position(DockPosition::Left);
            let right_dock = workspace.dock_at_position(DockPosition::Right);
            assert!(!left_dock.read(cx).is_open());
            assert!(!right_dock.read(cx).is_open());
        });

        workspace.update_in(cx, |workspace, window, cx| {
            // Toggle again - should reopen both
            workspace.toggle_all_docks(&ToggleAllDocks, window, cx);

            let left_dock = workspace.dock_at_position(DockPosition::Left);
            let right_dock = workspace.dock_at_position(DockPosition::Right);
            assert!(left_dock.read(cx).is_open());
            assert!(right_dock.read(cx).is_open());
        });
    }

    #[gpui::test]
    async fn test_toggle_all_with_manual_close(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            // Open two docks
            let left_dock = workspace.dock_at_position(DockPosition::Left);
            let right_dock = workspace.dock_at_position(DockPosition::Right);

            left_dock.update(cx, |dock, cx| dock.set_open(true, window, cx));
            right_dock.update(cx, |dock, cx| dock.set_open(true, window, cx));

            assert!(left_dock.read(cx).is_open());
            assert!(right_dock.read(cx).is_open());
        });

        workspace.update_in(cx, |workspace, window, cx| {
            // Close them manually
            workspace.toggle_dock(DockPosition::Left, window, cx);
            workspace.toggle_dock(DockPosition::Right, window, cx);

            let left_dock = workspace.dock_at_position(DockPosition::Left);
            let right_dock = workspace.dock_at_position(DockPosition::Right);
            assert!(!left_dock.read(cx).is_open());
            assert!(!right_dock.read(cx).is_open());
        });

        workspace.update_in(cx, |workspace, window, cx| {
            // Toggle all docks - only last closed (right dock) should reopen
            workspace.toggle_all_docks(&ToggleAllDocks, window, cx);

            let left_dock = workspace.dock_at_position(DockPosition::Left);
            let right_dock = workspace.dock_at_position(DockPosition::Right);
            assert!(!left_dock.read(cx).is_open());
            assert!(right_dock.read(cx).is_open());
        });
    }

    #[gpui::test]
    async fn test_toggle_all_docks_after_dock_move(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        // Open two docks (left and right) with one panel each
        let (left_panel, right_panel) = workspace.update_in(cx, |workspace, window, cx| {
            let left_panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
            workspace.add_panel(left_panel.clone(), window, cx);

            let right_panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 101, cx));
            workspace.add_panel(right_panel.clone(), window, cx);

            workspace.toggle_dock(DockPosition::Left, window, cx);
            workspace.toggle_dock(DockPosition::Right, window, cx);

            // Verify initial state
            assert!(
                workspace.left_dock().read(cx).is_open(),
                "Left dock should be open"
            );
            assert_eq!(
                workspace
                    .left_dock()
                    .read(cx)
                    .visible_panel()
                    .unwrap()
                    .panel_id(),
                left_panel.panel_id(),
                "Left panel should be visible in left dock"
            );
            assert!(
                workspace.right_dock().read(cx).is_open(),
                "Right dock should be open"
            );
            assert_eq!(
                workspace
                    .right_dock()
                    .read(cx)
                    .visible_panel()
                    .unwrap()
                    .panel_id(),
                right_panel.panel_id(),
                "Right panel should be visible in right dock"
            );
            assert!(
                !workspace.bottom_dock().read(cx).is_open(),
                "Bottom dock should be closed"
            );

            (left_panel, right_panel)
        });

        // Focus the left panel and move it to the next position (bottom dock)
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx); // Focus left panel
            assert!(
                left_panel.read(cx).focus_handle(cx).is_focused(window),
                "Left panel should be focused"
            );
        });

        cx.dispatch_action(MoveFocusedPanelToNextPosition);

        // Verify the left panel has moved to the bottom dock, and the bottom dock is now open
        workspace.update(cx, |workspace, cx| {
            assert!(
                !workspace.left_dock().read(cx).is_open(),
                "Left dock should be closed"
            );
            assert!(
                workspace.bottom_dock().read(cx).is_open(),
                "Bottom dock should now be open"
            );
            assert_eq!(
                left_panel.read(cx).position,
                DockPosition::Bottom,
                "Left panel should now be in the bottom dock"
            );
            assert_eq!(
                workspace
                    .bottom_dock()
                    .read(cx)
                    .visible_panel()
                    .unwrap()
                    .panel_id(),
                left_panel.panel_id(),
                "Left panel should be the visible panel in the bottom dock"
            );
        });

        // Toggle all docks off
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_all_docks(&ToggleAllDocks, window, cx);
            assert!(
                !workspace.left_dock().read(cx).is_open(),
                "Left dock should be closed"
            );
            assert!(
                !workspace.right_dock().read(cx).is_open(),
                "Right dock should be closed"
            );
            assert!(
                !workspace.bottom_dock().read(cx).is_open(),
                "Bottom dock should be closed"
            );
        });

        // Toggle all docks back on and verify positions are restored
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_all_docks(&ToggleAllDocks, window, cx);
            assert!(
                !workspace.left_dock().read(cx).is_open(),
                "Left dock should remain closed"
            );
            assert!(
                workspace.right_dock().read(cx).is_open(),
                "Right dock should remain open"
            );
            assert!(
                workspace.bottom_dock().read(cx).is_open(),
                "Bottom dock should remain open"
            );
            assert_eq!(
                left_panel.read(cx).position,
                DockPosition::Bottom,
                "Left panel should remain in the bottom dock"
            );
            assert_eq!(
                right_panel.read(cx).position,
                DockPosition::Right,
                "Right panel should remain in the right dock"
            );
            assert_eq!(
                workspace
                    .bottom_dock()
                    .read(cx)
                    .visible_panel()
                    .unwrap()
                    .panel_id(),
                left_panel.panel_id(),
                "Left panel should be the visible panel in the right dock"
            );
        });
    }

    #[gpui::test]
    async fn test_join_pane_into_next(cx: &mut gpui::TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        // Let's arrange the panes like this:
        //
        // +-----------------------+
        // |         top           |
        // +------+--------+-------+
        // | left | center | right |
        // +------+--------+-------+
        // |        bottom         |
        // +-----------------------+

        let top_item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "top.txt", cx)])
        });
        let bottom_item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(2, "bottom.txt", cx)])
        });
        let left_item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(3, "left.txt", cx)])
        });
        let right_item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(4, "right.txt", cx)])
        });
        let center_item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(5, "center.txt", cx)])
        });

        let top_pane_id = workspace.update_in(cx, |workspace, window, cx| {
            let top_pane_id = workspace.active_pane().entity_id();
            workspace.add_item_to_active_pane(Box::new(top_item.clone()), None, false, window, cx);
            workspace.split_pane(
                workspace.active_pane().clone(),
                SplitDirection::Down,
                window,
                cx,
            );
            top_pane_id
        });
        let bottom_pane_id = workspace.update_in(cx, |workspace, window, cx| {
            let bottom_pane_id = workspace.active_pane().entity_id();
            workspace.add_item_to_active_pane(
                Box::new(bottom_item.clone()),
                None,
                false,
                window,
                cx,
            );
            workspace.split_pane(
                workspace.active_pane().clone(),
                SplitDirection::Up,
                window,
                cx,
            );
            bottom_pane_id
        });
        let left_pane_id = workspace.update_in(cx, |workspace, window, cx| {
            let left_pane_id = workspace.active_pane().entity_id();
            workspace.add_item_to_active_pane(Box::new(left_item.clone()), None, false, window, cx);
            workspace.split_pane(
                workspace.active_pane().clone(),
                SplitDirection::Right,
                window,
                cx,
            );
            left_pane_id
        });
        let right_pane_id = workspace.update_in(cx, |workspace, window, cx| {
            let right_pane_id = workspace.active_pane().entity_id();
            workspace.add_item_to_active_pane(
                Box::new(right_item.clone()),
                None,
                false,
                window,
                cx,
            );
            workspace.split_pane(
                workspace.active_pane().clone(),
                SplitDirection::Left,
                window,
                cx,
            );
            right_pane_id
        });
        let center_pane_id = workspace.update_in(cx, |workspace, window, cx| {
            let center_pane_id = workspace.active_pane().entity_id();
            workspace.add_item_to_active_pane(
                Box::new(center_item.clone()),
                None,
                false,
                window,
                cx,
            );
            center_pane_id
        });
        cx.executor().run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert_eq!(center_pane_id, workspace.active_pane().entity_id());

            // Join into next from center pane into right
            workspace.join_pane_into_next(workspace.active_pane().clone(), window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let active_pane = workspace.active_pane();
            assert_eq!(right_pane_id, active_pane.entity_id());
            assert_eq!(2, active_pane.read(cx).items_len());
            let item_ids_in_pane =
                HashSet::from_iter(active_pane.read(cx).items().map(|item| item.item_id()));
            assert!(item_ids_in_pane.contains(&center_item.item_id()));
            assert!(item_ids_in_pane.contains(&right_item.item_id()));

            // Join into next from right pane into bottom
            workspace.join_pane_into_next(workspace.active_pane().clone(), window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let active_pane = workspace.active_pane();
            assert_eq!(bottom_pane_id, active_pane.entity_id());
            assert_eq!(3, active_pane.read(cx).items_len());
            let item_ids_in_pane =
                HashSet::from_iter(active_pane.read(cx).items().map(|item| item.item_id()));
            assert!(item_ids_in_pane.contains(&center_item.item_id()));
            assert!(item_ids_in_pane.contains(&right_item.item_id()));
            assert!(item_ids_in_pane.contains(&bottom_item.item_id()));

            // Join into next from bottom pane into left
            workspace.join_pane_into_next(workspace.active_pane().clone(), window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let active_pane = workspace.active_pane();
            assert_eq!(left_pane_id, active_pane.entity_id());
            assert_eq!(4, active_pane.read(cx).items_len());
            let item_ids_in_pane =
                HashSet::from_iter(active_pane.read(cx).items().map(|item| item.item_id()));
            assert!(item_ids_in_pane.contains(&center_item.item_id()));
            assert!(item_ids_in_pane.contains(&right_item.item_id()));
            assert!(item_ids_in_pane.contains(&bottom_item.item_id()));
            assert!(item_ids_in_pane.contains(&left_item.item_id()));

            // Join into next from left pane into top
            workspace.join_pane_into_next(workspace.active_pane().clone(), window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let active_pane = workspace.active_pane();
            assert_eq!(top_pane_id, active_pane.entity_id());
            assert_eq!(5, active_pane.read(cx).items_len());
            let item_ids_in_pane =
                HashSet::from_iter(active_pane.read(cx).items().map(|item| item.item_id()));
            assert!(item_ids_in_pane.contains(&center_item.item_id()));
            assert!(item_ids_in_pane.contains(&right_item.item_id()));
            assert!(item_ids_in_pane.contains(&bottom_item.item_id()));
            assert!(item_ids_in_pane.contains(&left_item.item_id()));
            assert!(item_ids_in_pane.contains(&top_item.item_id()));

            // Single pane left: no-op
            workspace.join_pane_into_next(workspace.active_pane().clone(), window, cx)
        });

        workspace.update(cx, |workspace, _cx| {
            let active_pane = workspace.active_pane();
            assert_eq!(top_pane_id, active_pane.entity_id());
        });
    }

    fn add_an_item_to_active_pane(
        cx: &mut VisualTestContext,
        workspace: &Entity<Workspace>,
        item_id: u64,
    ) -> Entity<TestItem> {
        let item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(
                item_id,
                "item{item_id}.txt",
                cx,
            )])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, false, window, cx);
        });
        item
    }

    fn split_pane(cx: &mut VisualTestContext, workspace: &Entity<Workspace>) -> Entity<Pane> {
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(
                workspace.active_pane().clone(),
                SplitDirection::Right,
                window,
                cx,
            )
        })
    }

    fn render_center_group(
        workspace: &Workspace,
        window: &mut Window,
        cx: &mut App,
    ) -> pane_group::PaneRenderResult {
        workspace.center.root.render(
            0,
            None,
            None,
            &PaneRenderContext {
                follower_states: &workspace.follower_states,
                active_call: workspace.active_call(),
                active_pane: &workspace.active_pane,
                app_state: &workspace.app_state,
                project: &workspace.project,
                workspace: &workspace.weak_self,
            },
            window,
            cx,
        )
    }

    #[gpui::test]
    async fn test_active_pane_decorations_follow_window_focus(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        // Decorations are only painted for splits, so a second pane is needed.
        add_an_item_to_active_pane(cx, &workspace, 1);
        let second_pane = split_pane(cx, &workspace);
        add_an_item_to_active_pane(cx, &workspace, 2);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 0, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert_eq!(workspace.active_pane(), &second_pane);
            let result = render_center_group(workspace, window, cx);
            assert!(result.contains_active_pane);
            assert_eq!(
                result.decorated_pane_ix,
                Some(1),
                "the active pane should be decorated while it has focus"
            );
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |_, window, cx| {
            assert!(panel.focus_handle(cx).is_focused(window));
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert_eq!(workspace.active_pane(), &second_pane);
            let result = render_center_group(workspace, window, cx);
            assert!(result.contains_active_pane);
            assert_eq!(
                result.decorated_pane_ix, None,
                "an unfocused group should not decorate its active pane"
            );
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let focus_handle = workspace.active_pane().read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            let result = render_center_group(workspace, window, cx);
            assert_eq!(result.decorated_pane_ix, Some(1));
        });
    }

    struct TestCentralView {
        focus_handle: FocusHandle,
    }

    impl Render for TestCentralView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().track_focus(&self.focus_handle)
        }
    }

    fn register_test_central_view(cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            register_central_view(cx, |_, _, cx| {
                let view = cx.new(|cx| TestCentralView {
                    focus_handle: cx.focus_handle(),
                });
                let focus_handle = view.read(cx).focus_handle.clone();
                (view.into(), focus_handle)
            });
        });
    }

    #[gpui::test]
    async fn test_workspace_mode_stays_in_code_without_a_central_view(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        workspace.update_in(cx, |workspace, window, cx| {
            assert_eq!(workspace.mode(), WorkspaceMode::Code);
            workspace.show_central(&ShowCentral, window, cx);
            assert_eq!(workspace.mode(), WorkspaceMode::Code);
            workspace.toggle_mode(&ToggleMode, window, cx);
            assert_eq!(workspace.mode(), WorkspaceMode::Code);
        });
    }

    #[gpui::test]
    async fn test_workspace_mode_is_saved_and_restored(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        register_test_central_view(cx);
        let database = cx.update(|_, cx| WorkspaceDb::global(cx));
        let workspace_id = database.next_id().await.unwrap();

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.set_database_id(workspace_id);
            workspace.toggle_mode(&ToggleMode, window, cx);
            assert_eq!(workspace.mode(), WorkspaceMode::Central);
            assert!(workspace.visible_central_view().is_some());
        });
        cx.run_until_parked();
        assert_eq!(
            database.workspace_mode(workspace_id).unwrap().flatten(),
            Some("central".to_string())
        );

        let restored_project = Project::test(fs.clone(), None, cx).await;
        let restored =
            cx.new_window_entity(|window, cx| Workspace::test_new(restored_project, window, cx));
        restored.update_in(cx, |workspace, window, cx| {
            workspace.set_database_id(workspace_id);
            assert_eq!(workspace.mode(), WorkspaceMode::Code);
            workspace.restore_mode(workspace_id, window, cx);
            assert_eq!(workspace.mode(), WorkspaceMode::Central);
            workspace.show_code(&ShowCode, window, cx);
            assert_eq!(workspace.mode(), WorkspaceMode::Code);
            assert!(workspace.visible_central_view().is_none());
        });
        cx.run_until_parked();
        assert_eq!(
            database.workspace_mode(workspace_id).unwrap().flatten(),
            Some("code".to_string())
        );

        let fresh_project = Project::test(fs, None, cx).await;
        let fresh =
            cx.new_window_entity(|window, cx| Workspace::test_new(fresh_project, window, cx));
        fresh.update_in(cx, |workspace, window, cx| {
            workspace.restore_mode(workspace_id, window, cx);
            assert_eq!(workspace.mode(), WorkspaceMode::Code);
        });
    }

    #[gpui::test]
    async fn test_centered_layout_with_zoomed_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        add_an_item_to_active_pane(cx, &workspace, 1);
        let second_pane = split_pane(cx, &workspace);
        add_an_item_to_active_pane(cx, &workspace, 2);

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_centered_layout(&ToggleCenteredLayout, window, cx);
        });
        cx.run_until_parked();

        assert_eq!(
            zoomed_padding_bounds(cx),
            (None, None),
            "nothing is zoomed, so the zoom overlay should not be padded"
        );

        second_pane.update_in(cx, |pane, window, cx| pane.zoom_in(&ZoomIn, window, cx));
        cx.run_until_parked();

        workspace.read_with(cx, |workspace, _| {
            assert_eq!(
                workspace.zoomed,
                Some(second_pane.downgrade().into()),
                "the pane should be zoomed"
            );
            assert_eq!(
                workspace.center.panes().len(),
                2,
                "the split should survive the zoom"
            );
        });

        assert_zoomed_pane_is_padded(cx);

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_centered_layout(&ToggleCenteredLayout, window, cx);
        });
        cx.run_until_parked();

        assert_eq!(
            zoomed_padding_bounds(cx),
            (None, None),
            "turning the centered layout off should remove the padding"
        );

        workspace.read_with(cx, |workspace, _| {
            assert_eq!(
                workspace.zoomed,
                Some(second_pane.downgrade().into()),
                "the pane should stay zoomed while toggling the centered layout"
            );
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_centered_layout(&ToggleCenteredLayout, window, cx);
        });
        cx.run_until_parked();

        assert_zoomed_pane_is_padded(cx);
    }

    #[gpui::test]
    async fn test_centered_layout_with_zoomed_dock(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        add_an_item_to_active_pane(cx, &workspace, 1);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_centered_layout(&ToggleCenteredLayout, window, cx);
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.toggle_dock(DockPosition::Right, window, cx);
            panel
        });
        cx.run_until_parked();

        panel.update(cx, |_, cx| cx.emit(PanelEvent::ZoomIn));
        cx.run_until_parked();

        workspace.read_with(cx, |workspace, _| {
            assert!(workspace.centered_layout);
            assert_eq!(workspace.zoomed, Some(panel.to_any().downgrade()));
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Right));
        });
        assert_eq!(
            zoomed_padding_bounds(cx),
            (None, None),
            "a zoomed dock should not receive centered layout padding"
        );
    }

    fn zoomed_padding_bounds(
        cx: &mut VisualTestContext,
    ) -> (Option<Bounds<Pixels>>, Option<Bounds<Pixels>>) {
        (
            cx.debug_bounds("zoomed_centered_layout_left_padding"),
            cx.debug_bounds("zoomed_centered_layout_right_padding"),
        )
    }

    fn assert_zoomed_pane_is_padded(cx: &mut VisualTestContext) {
        let (Some(left), Some(right)) = zoomed_padding_bounds(cx) else {
            panic!("a centered zoomed pane should have padding on both sides");
        };
        let content = cx
            .debug_bounds("zoomed_centered_layout_content")
            .expect("a centered zoomed pane should render its content");
        assert!(left.size.width > px(0.));
        assert_eq!(
            left.size.width, right.size.width,
            "the zoomed pane should be horizontally centered"
        );
        assert!(content.size.width > px(0.));
        assert!(
            left.right() <= content.left() && content.right() <= right.left(),
            "the zoomed pane should sit between the paddings: left {left:?}, content {content:?}, right {right:?}"
        );
    }

    #[gpui::test]
    async fn test_join_all_panes(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        add_an_item_to_active_pane(cx, &workspace, 1);
        split_pane(cx, &workspace);
        add_an_item_to_active_pane(cx, &workspace, 2);
        split_pane(cx, &workspace); // empty pane
        split_pane(cx, &workspace);
        let last_item = add_an_item_to_active_pane(cx, &workspace, 3);

        cx.executor().run_until_parked();

        workspace.update(cx, |workspace, cx| {
            let num_panes = workspace.panes().len();
            let num_items_in_current_pane = workspace.active_pane().read(cx).items().count();
            let active_item = workspace
                .active_pane()
                .read(cx)
                .active_item()
                .expect("item is in focus");

            assert_eq!(num_panes, 4);
            assert_eq!(num_items_in_current_pane, 1);
            assert_eq!(active_item.item_id(), last_item.item_id());
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.join_all_panes(window, cx);
        });

        workspace.update(cx, |workspace, cx| {
            let num_panes = workspace.panes().len();
            let num_items_in_current_pane = workspace.active_pane().read(cx).items().count();
            let active_item = workspace
                .active_pane()
                .read(cx)
                .active_item()
                .expect("item is in focus");

            assert_eq!(num_panes, 1);
            assert_eq!(num_items_in_current_pane, 3);
            assert_eq!(active_item.item_id(), last_item.item_id());
        });
    }

    #[gpui::test]
    async fn test_flexible_dock_sizing(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new_flexible(DockPosition::Left, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.toggle_dock(DockPosition::Left, window, cx);

            let left_dock = workspace.left_dock().clone();
            left_dock.update(cx, |dock, cx| {
                dock.set_panel_size_state(
                    &panel,
                    dock::PanelSizeState {
                        size: None,
                        flex: Some(1.0),
                    },
                    cx,
                );
            });
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let item = cx.new(|cx| {
                TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "one.txt", cx)])
            });
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
            workspace.bounds.size.width = px(1920.);

            let dock = workspace.left_dock().read(cx);
            let initial_width = workspace
                .dock_size(&dock, window, cx)
                .expect("flexible dock should have an initial width");

            assert_eq!(initial_width, px(960.));
        });

        workspace.update_in(cx, |workspace, window, cx| {
            // Rendering between updates resets the bounds to the window's inner area.
            workspace.bounds.size.width = px(1920.);
            workspace.split_pane(
                workspace.active_pane().clone(),
                SplitDirection::Right,
                window,
                cx,
            );

            let center_column_count = workspace.center.full_height_column_count();
            assert_eq!(center_column_count, 2);

            let dock = workspace.left_dock().read(cx);
            assert_eq!(workspace.dock_size(&dock, window, cx).unwrap(), px(640.));

            workspace.bounds.size.width = px(2400.);

            let dock = workspace.left_dock().read(cx);
            assert_eq!(workspace.dock_size(&dock, window, cx).unwrap(), px(800.));
        });
    }

    #[gpui::test]
    async fn test_clamp_panel_size_only_skips_flexible_width(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        workspace.update_in(cx, |workspace, window, cx| {
            let bottom_panel = cx.new(|cx| TestPanel::new_flexible(DockPosition::Bottom, 100, cx));
            // The right dock always sizes in pixels; the left one can be flexible.
            let left_panel = cx.new(|cx| TestPanel::new_flexible(DockPosition::Left, 100, cx));
            workspace.add_panel(bottom_panel.clone(), window, cx);
            workspace.add_panel(left_panel.clone(), window, cx);

            let max_size = px(200.);
            workspace.bottom_dock().update(cx, |dock, cx| {
                dock.clamp_panel_size(max_size, window, cx);
                assert_eq!(
                    dock.stored_panel_size_state(&bottom_panel)
                        .and_then(|state| state.size),
                    Some(max_size - dock::RESIZE_HANDLE_SIZE)
                );
            });
            workspace.left_dock().update(cx, |dock, cx| {
                dock.clamp_panel_size(max_size, window, cx);
                assert_eq!(
                    dock.stored_panel_size_state(&left_panel)
                        .and_then(|state| state.size),
                    None
                );
            });
        });
    }

    #[gpui::test]
    async fn test_panel_size_state_persistence(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        // Fixed-width panel: pixel size is persisted to KVP and restored on re-add.
        {
            let project = Project::test(fs.clone(), [], cx).await;
            let (multi_workspace, cx) =
                cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
            let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

            workspace.update(cx, |workspace, _cx| {
                workspace.set_random_database_id();
                workspace.bounds.size.width = px(800.);
            });

            let panel = workspace.update_in(cx, |workspace, window, cx| {
                let panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
                workspace.add_panel(panel.clone(), window, cx);
                workspace.toggle_dock(DockPosition::Left, window, cx);
                panel
            });

            workspace.update_in(cx, |workspace, window, cx| {
                workspace.resize_left_dock(px(350.), window, cx);
            });

            cx.run_until_parked();

            let persisted = workspace.read_with(cx, |workspace, cx| {
                workspace.persisted_panel_size_state(TestPanel::panel_key(), cx)
            });
            assert_eq!(
                persisted.and_then(|s| s.size),
                Some(px(350.)),
                "fixed-width panel size should be persisted to KVP"
            );

            // Remove the panel and re-add a fresh instance with the same key.
            // The new instance should have its size state restored from KVP.
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.remove_panel(&panel, window, cx);
            });

            workspace.update_in(cx, |workspace, window, cx| {
                let new_panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
                workspace.add_panel(new_panel, window, cx);

                let left_dock = workspace.left_dock().read(cx);
                let size_state = left_dock
                    .panel::<TestPanel>()
                    .and_then(|p| left_dock.stored_panel_size_state(&p));
                assert_eq!(
                    size_state.and_then(|s| s.size),
                    Some(px(350.)),
                    "re-added fixed-width panel should restore persisted size from KVP"
                );
            });
        }

        // Flexible panel: both pixel size and ratio are persisted and restored. Flexible
        // sizing lives on the left dock: the right one always sizes in pixels.
        {
            let project = Project::test(fs.clone(), [], cx).await;
            let (multi_workspace, cx) =
                cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
            let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

            workspace.update(cx, |workspace, _cx| {
                workspace.set_random_database_id();
                workspace.bounds.size.width = px(800.);
            });

            let panel = workspace.update_in(cx, |workspace, window, cx| {
                let item = cx.new(|cx| {
                    TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "one.txt", cx)])
                });
                workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);

                let panel = cx.new(|cx| TestPanel::new_flexible(DockPosition::Left, 100, cx));
                workspace.add_panel(panel.clone(), window, cx);
                workspace.toggle_dock(DockPosition::Left, window, cx);
                panel
            });

            workspace.update_in(cx, |workspace, window, cx| {
                workspace.resize_left_dock(px(300.), window, cx);
            });

            cx.run_until_parked();

            let persisted = workspace
                .read_with(cx, |workspace, cx| {
                    workspace.persisted_panel_size_state(TestPanel::panel_key(), cx)
                })
                .expect("flexible panel state should be persisted to KVP");
            assert_eq!(
                persisted.size, None,
                "flexible panel should not persist a redundant pixel size"
            );
            let original_ratio = persisted.flex.expect("panel's flex should be persisted");

            // Remove the panel and re-add: both size and ratio should be restored.
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.remove_panel(&panel, window, cx);
            });

            workspace.update_in(cx, |workspace, window, cx| {
                let new_panel = cx.new(|cx| TestPanel::new_flexible(DockPosition::Left, 100, cx));
                workspace.add_panel(new_panel, window, cx);

                let left_dock = workspace.left_dock().read(cx);
                let size_state = left_dock
                    .panel::<TestPanel>()
                    .and_then(|p| left_dock.stored_panel_size_state(&p))
                    .expect("re-added flexible panel should have restored size state from KVP");
                assert_eq!(
                    size_state.size, None,
                    "re-added flexible panel should not have a persisted pixel size"
                );
                assert_eq!(
                    size_state.flex,
                    Some(original_ratio),
                    "re-added flexible panel should restore persisted flex"
                );
            });
        }
    }

    #[gpui::test]
    async fn test_default_size_change_resets_saved_size(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
            workspace.bounds.size.width = px(800.);
        });

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.toggle_dock(DockPosition::Left, window, cx);
            panel
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.resize_left_dock(px(350.), window, cx);
        });

        cx.run_until_parked();

        let dock_size = workspace.read_with(cx, |workspace, cx| {
            workspace
                .left_dock()
                .read(cx)
                .panel::<TestPanel>()
                .and_then(|panel| {
                    workspace
                        .left_dock()
                        .read(cx)
                        .stored_panel_size_state(&panel)
                })
                .and_then(|s| s.size)
        });
        assert_eq!(dock_size, Some(px(350.)));

        panel.update(cx, |panel, cx| {
            panel.default_size = px(500.);
            cx.update_global::<SettingsStore, _>(|_, _| {});
        });

        cx.run_until_parked();

        let dock_size = workspace.read_with(cx, |workspace, cx| {
            workspace
                .left_dock()
                .read(cx)
                .panel::<TestPanel>()
                .and_then(|panel| {
                    workspace
                        .left_dock()
                        .read(cx)
                        .stored_panel_size_state(&panel)
                })
                .and_then(|s| s.size)
        });
        assert_eq!(
            dock_size, None,
            "saved size should be cleared after default_size changes"
        );
    }

    #[gpui::test]
    async fn test_reset_all_panel_sizes_in_dock(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.resize_all_panels_in_dock =
                    Some(vec![settings::DockPosition::Left]);
            });
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());

        let (first_panel, second_panel) = workspace.update_in(cx, |workspace, window, cx| {
            let first_panel = cx.new(|cx| {
                let mut panel = TestPanel::new(DockPosition::Left, 100, cx);
                panel.default_size = px(350.);
                panel
            });
            let second_panel = cx.new(|cx| {
                let mut panel = TestPanel::new(DockPosition::Left, 200, cx);
                panel.default_size = px(500.);
                panel
            });
            workspace.add_panel(first_panel.clone(), window, cx);
            workspace.add_panel(second_panel.clone(), window, cx);
            workspace.left_dock().update(cx, |dock, cx| {
                dock.activate_panel(0, window, cx);
                dock.set_open(true, window, cx);
            });
            workspace.resize_left_dock(px(400.), window, cx);
            (first_panel, second_panel)
        });

        cx.dispatch_action(ResetOpenDocksSize);

        workspace.update_in(cx, |workspace, window, cx| {
            let dock = workspace.left_dock().read(cx);
            let first_panel_size = dock.stored_panel_size(&first_panel, window, cx);
            let second_panel_size = dock.stored_panel_size(&second_panel, window, cx);

            assert_eq!(first_panel_size, Some(px(350.)));
            assert_eq!(second_panel_size, Some(px(350.)));
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.left_dock().update(cx, |dock, cx| {
                dock.activate_panel(1, window, cx);
            });
            workspace.resize_left_dock(px(450.), window, cx);
        });
        cx.dispatch_action(ResetOpenDocksSize);

        workspace.update_in(cx, |workspace, window, cx| {
            let dock = workspace.left_dock().read(cx);
            let first_panel_size = dock.stored_panel_size(&first_panel, window, cx);
            let second_panel_size = dock.stored_panel_size(&second_panel, window, cx);

            assert_eq!(first_panel_size, Some(px(500.)));
            assert_eq!(second_panel_size, Some(px(500.)));
        });

        first_panel.update(cx, |panel, _| panel.flexible = true);
        second_panel.update(cx, |panel, _| panel.flexible = true);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.resize_left_dock(px(350.), window, cx);
            workspace.left_dock().update(cx, |dock, cx| {
                dock.reset_panel_sizes(window, cx);
            });
            let dock = workspace.left_dock().read(cx);
            let first_panel_flex = dock
                .stored_panel_size_state(&first_panel)
                .and_then(|state| state.flex);
            let second_panel_flex = dock
                .stored_panel_size_state(&second_panel)
                .and_then(|state| state.flex);

            assert_eq!(
                workspace.dock_size(&dock, window, cx),
                Some(workspace.bounds.size.width / 2.)
            );
            assert!(first_panel_flex.is_none());
            assert!(second_panel_flex.is_none());
        });

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.resize_all_panels_in_dock = Some(Vec::new());
            });
        });
        workspace.update_in(cx, |workspace, window, cx| {
            first_panel.update(cx, |panel, _| panel.flexible = false);
            second_panel.update(cx, |panel, _| panel.flexible = false);
            workspace.left_dock().update(cx, |dock, cx| {
                dock.activate_panel(0, window, cx);
            });
            workspace.resize_left_dock(px(400.), window, cx);
            workspace.left_dock().update(cx, |dock, cx| {
                dock.reset_panel_sizes(window, cx);
            });

            let dock = workspace.left_dock().read(cx);
            let first_panel_size = dock.stored_panel_size(&first_panel, window, cx);
            let second_panel_size = dock.stored_panel_size(&second_panel, window, cx);

            assert_eq!(first_panel_size, Some(px(350.)));
            assert_eq!(second_panel_size, Some(px(500.)));
        });
    }

    #[gpui::test]
    async fn test_reset_panel_mixed_modes(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.resize_all_panels_in_dock =
                    Some(vec![settings::DockPosition::Left]);
            });
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());

        // Create 4 panels, 2 with fixed width and another 2 with flexible width
        // so that we can later confirm that updating a flexible width panel
        // only affects other flexible panels, and the same with fixed width
        // panels.
        let (fixed_panel_a, fixed_panel_b, flexible_panel_a, flexible_panel_b) = workspace
            .update_in(cx, |workspace, window, cx| {
                let fixed_panel_a = cx.new(|cx| {
                    let mut panel = TestPanel::new(DockPosition::Left, 100, cx);
                    panel.default_size = px(350.);
                    panel
                });

                let fixed_panel_b = cx.new(|cx| {
                    let mut panel = TestPanel::new(DockPosition::Left, 200, cx);
                    panel.default_size = px(375.);
                    panel
                });

                let flexible_panel_a =
                    cx.new(|cx| TestPanel::new_flexible(DockPosition::Left, 300, cx));

                let flexible_panel_b =
                    cx.new(|cx| TestPanel::new_flexible(DockPosition::Left, 400, cx));

                workspace.add_panel(fixed_panel_a.clone(), window, cx);
                workspace.add_panel(fixed_panel_b.clone(), window, cx);
                workspace.add_panel(flexible_panel_a.clone(), window, cx);
                workspace.add_panel(flexible_panel_b.clone(), window, cx);

                (
                    fixed_panel_a,
                    fixed_panel_b,
                    flexible_panel_a,
                    flexible_panel_b,
                )
            });

        // We'll start by activating one of the flexible panels and ensuring
        // that resizing the dock will sync the state between the flexible
        // panels.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.left_dock().update(cx, |dock, cx| {
                dock.activate_panel(2, window, cx);
                dock.set_open(true, window, cx);
            });

            workspace.resize_left_dock(px(450.0), window, cx);

            let dock = workspace.left_dock().read(cx);
            let fixed_panel_a_size = dock.stored_panel_size(&fixed_panel_a, window, cx);
            let fixed_panel_b_size = dock.stored_panel_size(&fixed_panel_b, window, cx);
            let flexible_panel_a_flex = dock
                .stored_panel_size_state(&flexible_panel_a)
                .and_then(|state| state.flex);
            let flexible_panel_b_flex = dock
                .stored_panel_size_state(&flexible_panel_b)
                .and_then(|state| state.flex);

            assert_eq!(fixed_panel_a_size, Some(px(350.)));
            assert_eq!(fixed_panel_b_size, Some(px(375.)));
            assert!(flexible_panel_a_flex.is_some());
            assert_eq!(flexible_panel_a_flex, flexible_panel_b_flex);
        });

        // Resetting the active panel's size should continue syncing the state
        // between flexible width panels but not affect fixed width panels.
        cx.dispatch_action(ResetOpenDocksSize);

        workspace.update_in(cx, |workspace, window, cx| {
            let dock = workspace.left_dock().read(cx);
            let fixed_panel_a_size = dock.stored_panel_size(&fixed_panel_a, window, cx);
            let fixed_panel_b_size = dock.stored_panel_size(&fixed_panel_b, window, cx);
            let flexible_panel_a_flex = dock
                .stored_panel_size_state(&flexible_panel_a)
                .and_then(|state| state.flex);
            let flexible_panel_b_flex = dock
                .stored_panel_size_state(&flexible_panel_b)
                .and_then(|state| state.flex);

            assert_eq!(fixed_panel_a_size, Some(px(350.)));
            assert_eq!(fixed_panel_b_size, Some(px(375.)));
            assert_eq!(flexible_panel_a_flex, None);
            assert_eq!(flexible_panel_b_flex, None);
        });

        // Lastly, activate a fixed width panel and ensure that resetting its
        // size will affect all other fixed width panels.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.left_dock().update(cx, |dock, cx| {
                dock.activate_panel(0, window, cx);
            });

            workspace.resize_left_dock(px(450.), window, cx);
        });

        cx.dispatch_action(ResetOpenDocksSize);

        workspace.update_in(cx, |workspace, window, cx| {
            let dock = workspace.left_dock().read(cx);
            let fixed_panel_a_size = dock.stored_panel_size(&fixed_panel_a, window, cx);
            let fixed_panel_b_size = dock.stored_panel_size(&fixed_panel_b, window, cx);
            let flexible_panel_a_flex = dock
                .stored_panel_size_state(&flexible_panel_a)
                .and_then(|state| state.flex);
            let flexible_panel_b_flex = dock
                .stored_panel_size_state(&flexible_panel_b)
                .and_then(|state| state.flex);

            assert_eq!(fixed_panel_a_size, Some(px(350.)));
            assert_eq!(fixed_panel_b_size, Some(px(350.)));
            assert_eq!(flexible_panel_a_flex, None);
            assert_eq!(flexible_panel_b_flex, None);
        });
    }

    /// Flexible widths come out of float divisions that differ in the last digit.
    fn assert_px_close(actual: Pixels, expected: Pixels, message: &str) {
        assert!(
            (f32::from(actual) - f32::from(expected)).abs() < 0.01,
            "{message}: {actual:?} vs {expected:?}"
        );
    }

    #[gpui::test]
    async fn test_flexible_panel_left_dock_sizing(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        workspace.update(cx, |workspace, _cx| {
            workspace.bounds.size.width = px(900.);
        });

        // Step 1: Add a tab to the center pane then open a flexible panel in the left
        // dock. With one full-width center pane the default ratio is 0.5, so the panel
        // and the center pane each take half the workspace width.
        workspace.update_in(cx, |workspace, window, cx| {
            let item = cx.new(|cx| {
                TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "one.txt", cx)])
            });
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);

            let panel = cx.new(|cx| TestPanel::new_flexible(DockPosition::Left, 100, cx));
            workspace.add_panel(panel, window, cx);
            workspace.toggle_dock(DockPosition::Left, window, cx);

            let left_dock = workspace.left_dock().read(cx);
            let left_width = workspace
                .dock_size(&left_dock, window, cx)
                .expect("left dock should have an active panel");

            assert_px_close(
                left_width,
                workspace.bounds.size.width / 2.,
                "flexible left panel should split evenly with the center pane",
            );
        });

        // Step 2: Split the center pane left/right. The flexible panel is treated as one
        // average center column, so with two center columns it should take one third of
        // the workspace width.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(
                workspace.active_pane().clone(),
                SplitDirection::Right,
                window,
                cx,
            );

            let left_dock = workspace.left_dock().read(cx);
            let left_width = workspace
                .dock_size(&left_dock, window, cx)
                .expect("left dock should still have an active panel after horizontal split");

            let expected = workspace.bounds.size.width / 3.;
            assert!(
                (f32::from(left_width) - f32::from(expected)).abs() < 0.01,
                "flexible left panel width should match the average center column width: {left_width:?} vs {expected:?}"
            );
        });

        // Step 3: Split the active center pane vertically (top/bottom). Vertical splits do
        // not change the number of center columns, so the flexible panel width stays the same.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(
                workspace.active_pane().clone(),
                SplitDirection::Down,
                window,
                cx,
            );

            let left_dock = workspace.left_dock().read(cx);
            let left_width = workspace
                .dock_size(&left_dock, window, cx)
                .expect("left dock should still have an active panel after vertical split");

            let expected = workspace.bounds.size.width / 3.;
            assert!(
                (f32::from(left_width) - f32::from(expected)).abs() < 0.01,
                "flexible left panel width should still match the average center column width: {left_width:?} vs {expected:?}"
            );
        });

        // Step 4: Open a fixed-width panel in the right dock. The right dock's default
        // size reduces the available width, so the flexible left panel keeps matching one
        // average center column within the remaining space.
        workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 200, cx));
            workspace.add_panel(panel, window, cx);
            workspace.toggle_dock(DockPosition::Right, window, cx);

            let right_dock = workspace.right_dock().read(cx);
            let right_width = workspace
                .dock_size(&right_dock, window, cx)
                .expect("right dock should have an active panel");

            let left_dock = workspace.left_dock().read(cx);
            let left_width = workspace
                .dock_size(&left_dock, window, cx)
                .expect("left dock should still have an active panel");

            let available_width = workspace.bounds.size.width - right_width;
            assert_px_close(
                left_width,
                available_width / 3.,
                "flexible left panel should keep matching one average center column",
            );
        });

        // Step 5: Toggle the right dock's panel to flexible. Now both docks use
        // column-equivalent flex sizing and the workspace width is divided among
        // left-flex, two center columns, and right-flex.
        workspace.update_in(cx, |workspace, window, cx| {
            let right_dock = workspace.right_dock().clone();
            let right_panel = right_dock
                .read(cx)
                .visible_panel()
                .expect("right dock should have a visible panel")
                .clone();
            workspace.toggle_dock_panel_flexible_size(
                &right_dock,
                right_panel.as_ref(),
                window,
                cx,
            );

            let right_dock = right_dock.read(cx);
            let right_panel = right_dock
                .visible_panel()
                .expect("right dock should still have a visible panel");
            assert!(
                right_panel.has_flexible_size(window, cx),
                "right panel should now be flexible"
            );

            let right_size_state = right_dock
                .stored_panel_size_state(right_panel.as_ref())
                .expect("right panel should have a stored size state after toggling");
            let right_flex = right_size_state
                .flex
                .expect("right panel should have a flex value after toggling");

            let left_dock = workspace.left_dock().read(cx);
            let left_width = workspace
                .dock_size(&left_dock, window, cx)
                .expect("left dock should still have an active panel");
            let right_width = workspace
                .dock_size(&right_dock, window, cx)
                .expect("right dock should still have an active panel");

            let left_flex = workspace
                .default_dock_flex(DockPosition::Left)
                .expect("left dock should have a default flex");
            let center_column_count = workspace.center.full_height_column_count() as f32;

            let total_flex = left_flex + center_column_count + right_flex;
            let expected_left = left_flex / total_flex * workspace.bounds.size.width;
            let expected_right = right_flex / total_flex * workspace.bounds.size.width;
            assert_eq!(
                left_width, expected_left,
                "flexible left panel should share workspace width via flex ratios"
            );
            assert_eq!(
                right_width, expected_right,
                "flexible right panel should share workspace width via flex ratios"
            );
        });
    }

    struct TestModal(FocusHandle);

    impl TestModal {
        fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
            Self(cx.focus_handle())
        }
    }

    impl EventEmitter<DismissEvent> for TestModal {}

    impl Focusable for TestModal {
        fn focus_handle(&self, _cx: &App) -> FocusHandle {
            self.0.clone()
        }
    }

    impl ModalView for TestModal {}

    impl Render for TestModal {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut Context<TestModal>,
        ) -> impl IntoElement {
            div().track_focus(&self.0)
        }
    }

    // Registers its focus handle as a reopenable picker on construction, like a real
    // `Picker` does, so the modal layer recognizes it by focus identity.
    struct ReopenableTestModal(FocusHandle);

    impl ReopenableTestModal {
        fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
            let focus_handle = cx.focus_handle();
            register_reopenable_picker(&focus_handle, cx);
            Self(focus_handle)
        }
    }

    impl EventEmitter<DismissEvent> for ReopenableTestModal {}

    impl Focusable for ReopenableTestModal {
        fn focus_handle(&self, _cx: &App) -> FocusHandle {
            self.0.clone()
        }
    }

    impl ModalView for ReopenableTestModal {}

    impl Render for ReopenableTestModal {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut Context<ReopenableTestModal>,
        ) -> impl IntoElement {
            div().track_focus(&self.0)
        }
    }

    #[gpui::test]
    async fn test_reopen_last_picker(cx: &mut gpui::TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        // A non-reopenable modal is dropped on dismissal and cannot be revealed.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, TestModal::new);
        });
        cx.executor().run_until_parked();
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<TestModal>(cx).is_some()
        }));
        workspace.update_in(cx, |workspace, window, cx| {
            let revealed = workspace.modal_layer.update(cx, |modal_layer, cx| {
                modal_layer.hide_modal(window, cx);
                modal_layer.reveal_stashed_modal(window, cx)
            });
            assert!(!revealed, "a non-reopenable modal should not be revealable");
        });

        // A reopenable modal is stashed on dismissal and revealed as the *same*
        // entity, so its prior state is preserved exactly.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, ReopenableTestModal::new);
        });
        cx.executor().run_until_parked();
        let original_id = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<ReopenableTestModal>(cx)
                .unwrap()
                .entity_id()
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .modal_layer
                .update(cx, |modal_layer, cx| modal_layer.hide_modal(window, cx));
        });
        cx.executor().run_until_parked();
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<ReopenableTestModal>(cx).is_none()
        }));
        workspace.update_in(cx, |workspace, window, cx| {
            let revealed = workspace.modal_layer.update(cx, |modal_layer, cx| {
                modal_layer.reveal_stashed_modal(window, cx)
            });
            assert!(revealed, "a reopenable modal should be revealable");
        });
        cx.executor().run_until_parked();
        let revealed_id = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<ReopenableTestModal>(cx)
                .unwrap()
                .entity_id()
        });
        assert_eq!(
            original_id, revealed_id,
            "reveal should restore the same modal entity rather than building a new one"
        );

        workspace.update_in(cx, |workspace, window, cx| {
            let revealed = workspace.modal_layer.update(cx, |modal_layer, cx| {
                modal_layer.reveal_stashed_modal(window, cx)
            });
            assert!(!revealed, "reveal should be a no-op while a modal is open");
        });

        // A non-reopenable modal must not discard the stash, which is what lets the
        // command palette be used to trigger the reopen.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .modal_layer
                .update(cx, |modal_layer, cx| modal_layer.hide_modal(window, cx));
            workspace.toggle_modal(window, cx, TestModal::new);
        });
        cx.executor().run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            let revealed = workspace.modal_layer.update(cx, |modal_layer, cx| {
                modal_layer.hide_modal(window, cx);
                modal_layer.reveal_stashed_modal(window, cx)
            });
            assert!(
                revealed,
                "a non-reopenable modal must not discard the stash"
            );
        });
        cx.executor().run_until_parked();

        // Reopen triggered from within a modal that dismisses asynchronously and
        // dispatches the action in the same cycle, as the command palette does.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .modal_layer
                .update(cx, |modal_layer, cx| modal_layer.hide_modal(window, cx));
            workspace.toggle_modal(window, cx, TestModal::new);
        });
        cx.executor().run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            // Mirror the command palette's confirm: emit DismissEvent on itself and
            // dispatch the reopen action within the same update.
            let palette = workspace.active_modal::<TestModal>(cx).unwrap();
            palette.update(cx, |_, cx| cx.emit(DismissEvent));
            workspace.reopen_last_picker(&ReopenLastPicker, window, cx);
        });
        cx.executor().run_until_parked();
        assert!(
            workspace.read_with(cx, |workspace, cx| workspace
                .active_modal::<ReopenableTestModal>(cx)
                .is_some()),
            "reopen triggered from within a dismissing modal should reveal the stash"
        );
    }

    #[gpui::test]
    async fn test_reopen_last_picker_with_active_leader_modal(cx: &mut gpui::TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        // Stash a reopenable modal.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, ReopenableTestModal::new);
        });
        cx.executor().run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .modal_layer
                .update(cx, |modal_layer, cx| modal_layer.hide_modal(window, cx));
        });
        cx.executor().run_until_parked();

        // A non-reopenable modal is already active when the reopen fires, and it
        // dismisses *after* the action rather than before it.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, TestModal::new);
        });
        cx.executor().run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            // Reopen fires first (chord completes and dispatches the action)...
            workspace.reopen_last_picker(&ReopenLastPicker, window, cx);
            // ...then the modal dismisses
            let modal = workspace.active_modal::<TestModal>(cx).unwrap();
            modal.update(cx, |_, cx| cx.emit(DismissEvent));
        });
        cx.executor().run_until_parked();
        assert!(
            workspace.read_with(cx, |workspace, cx| workspace
                .active_modal::<ReopenableTestModal>(cx)
                .is_some()),
            "reopen with an active modal that dismisses after the action should reveal the stash"
        );
    }

    /// Puts the window in a scene without applying a layout, for tests that declare
    /// slots by hand.
    fn enter_bare_scene(workspace: &mut Workspace) {
        workspace.active_scene = Some(SharedString::from("test"));
    }

    fn set_test_scenes(cx: &mut gpui::VisualTestContext, scenes: Vec<settings::SceneContent>) {
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.scenes = Some(scenes);
                })
            });
        });
    }

    #[gpui::test]
    async fn test_content_kind_routing(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let editor_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Declaring a slot is what makes routing happen; without one, callers keep their
        // own placement so dock mode is unaffected.
        workspace.update_in(cx, |workspace, _, cx| {
            assert!(
                workspace
                    .pane_for_kind(&ContentKind::terminal(), cx)
                    .is_none()
            );
            enter_bare_scene(workspace);
            workspace.set_pane_kinds(&editor_pane, vec![ContentKind::editor()], cx);
        });

        let terminal_pane = workspace.update_in(cx, |workspace, window, cx| {
            let pane = workspace.add_pane(window, cx);
            workspace.set_pane_kinds(&pane, vec![ContentKind::terminal()], cx);
            pane
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let item = cx.new(|cx| TestItem::new(cx));
            assert!(workspace.add_item_to_kind_slot(
                &ContentKind::terminal(),
                Box::new(item),
                false,
                window,
                cx,
            ));
        });

        cx.run_until_parked();

        workspace.update_in(cx, |workspace, _, cx| {
            assert_eq!(terminal_pane.read(cx).items_len(), 1);
            assert_eq!(editor_pane.read(cx).items_len(), 0);

            // A kind has one destination: claiming it elsewhere moves it.
            workspace.set_pane_kinds(&terminal_pane, vec![ContentKind::editor()], cx);
            assert!(!editor_pane.read(cx).accepts_kind(&ContentKind::editor()));
            assert_eq!(
                workspace.pane_for_kind(&ContentKind::editor(), cx),
                Some(terminal_pane.clone())
            );
        });
    }

    /// Docks legitimately host more than one panel of a type, so two entities of the same
    /// panel type can both be registered. Only one of them may become a tab: two tabs would
    /// render the panel twice, and dedup by entity id cannot see it since the ids differ.
    #[gpui::test]
    async fn test_two_panels_of_one_type_produce_a_single_tab(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        cx.update(|cx| register_panel_item::<TestPanel>(cx));
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let (first, second) = workspace.update_in(cx, |workspace, window, cx| {
            let first = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
            let second = cx.new(|cx| TestPanel::new(DockPosition::Right, 101, cx));
            assert_ne!(first.entity_id(), second.entity_id());
            workspace.add_panel(first.clone(), window, cx);
            workspace.add_panel(second.clone(), window, cx);
            (
                Arc::new(first) as Arc<dyn PanelHandle>,
                Arc::new(second) as Arc<dyn PanelHandle>,
            )
        });
        cx.run_until_parked();

        // No `run_until_parked` between the two opens: this is the apply-layout shape.
        workspace.update_in(cx, |workspace, window, cx| {
            let pane_a = workspace.add_panel_pane(window, cx);
            let pane_b = workspace.add_panel_pane(window, cx);
            workspace.open_panel_in_pane(&first, &pane_a, false, window, cx);
            workspace.open_panel_in_pane(&second, &pane_b, false, window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, _, cx| {
            let kind = ContentKind::panel("TestPanel");
            let tabs: usize = workspace
                .panes()
                .iter()
                .map(|pane| {
                    pane.read(cx)
                        .items()
                        .filter(|item| item.content_kind(cx).as_ref() == Some(&kind))
                        .count()
                })
                .sum();
            assert_eq!(tabs, 1, "one panel type must render as one tab");
        });
    }

    /// Applying a layout builds every slot in one synchronous pass, so dedup must not
    /// depend on the deferred `AddItem` event: it would hand out a second tab and the
    /// panel would render twice.
    #[gpui::test]
    async fn test_panel_is_not_duplicated_within_one_synchronous_pass(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| register_panel_item::<TestPanel>(cx));
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
            workspace.add_panel(panel, window, cx);
        });

        // No `run_until_parked` between the two calls: this is the apply-layout shape.
        let (first, second) = workspace.update_in(cx, |workspace, window, cx| {
            let panel = workspace.panel_of_type::<TestPanel>().unwrap();
            let pane_a = workspace.add_panel_pane(window, cx);
            let pane_b = workspace.add_panel_pane(window, cx);
            let first = workspace.open_panel_in_pane(&panel, &pane_a, false, window, cx);
            let second = workspace.open_panel_in_pane(&panel, &pane_b, false, window, cx);
            (first, second)
        });
        cx.run_until_parked();

        let first = first.expect("panel should open");
        let second = second.expect("panel should be revealed, not recreated");
        assert_eq!(
            first.item_id(),
            second.item_id(),
            "the same panel must not become two tabs"
        );

        workspace.update_in(cx, |workspace, _, cx| {
            let tabs: usize = workspace
                .panes()
                .iter()
                .map(|pane| pane.read(cx).items_len())
                .sum();
            assert_eq!(tabs, 1, "the panel must exist as exactly one tab");
        });
    }

    /// Dragging authors the layout, so the destination for a kind follows the drag — but
    /// only once the source pane holds nothing of that kind any more.
    #[gpui::test]
    async fn test_slot_declaration_follows_the_last_dragged_item(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let source = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let (destination, first, second) = workspace.update_in(cx, |workspace, window, cx| {
            workspace.set_pane_kinds(&source, vec![ContentKind::editor()], cx);
            let destination =
                workspace.split_pane(source.clone(), SplitDirection::Right, window, cx);

            let first = cx.new(|cx| TestItem::new(cx));
            let second = cx.new(|cx| TestItem::new(cx));
            source.update(cx, |source, cx| {
                source.add_item(Box::new(first.clone()), false, false, None, window, cx);
                source.add_item(Box::new(second.clone()), false, false, None, window, cx);
            });
            (destination, first, second)
        });
        cx.run_until_parked();

        // `split_pane` shares the kind with both halves; take it off the destination so
        // the move is observable.
        workspace.update_in(cx, |workspace, _, cx| {
            workspace.set_pane_kinds(&source, vec![ContentKind::editor()], cx);
            assert!(!destination.read(cx).accepts_kind(&ContentKind::editor()));
        });

        // TestItem reports no content kind, so a plain move must not touch declarations.
        cx.update(|window, cx| {
            move_item(
                &source,
                &destination,
                first.entity_id(),
                0,
                true,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        workspace.update_in(cx, |_, _, cx| {
            assert!(
                source.read(cx).accepts_kind(&ContentKind::editor()),
                "an item with no kind must not move the declaration"
            );
        });
        let _ = second;
    }

    #[gpui::test]
    async fn test_hiding_a_slot_keeps_its_place_and_contents(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let editor_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let terminal_pane = workspace.update_in(cx, |workspace, window, cx| {
            enter_bare_scene(workspace);
            workspace.set_pane_kinds(&editor_pane, vec![ContentKind::editor()], cx);
            let terminal_pane =
                workspace.split_pane(editor_pane.clone(), SplitDirection::Down, window, cx);
            workspace.set_pane_kinds(&terminal_pane, vec![ContentKind::terminal()], cx);
            let item = cx.new(|cx| TestItem::new(cx));
            workspace.add_item_to_kind_slot(
                &ContentKind::terminal(),
                Box::new(item),
                false,
                window,
                cx,
            );
            terminal_pane
        });
        cx.run_until_parked();

        let panes_before = workspace.read_with(cx, |workspace, _| workspace.panes().to_vec());

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.toggle_kind_slot(&ContentKind::terminal(), window, cx));
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, _, cx| {
            assert!(terminal_pane.read(cx).is_collapsed());
            // Hidden, not removed: the pane, its item and its routing all survive.
            assert_eq!(workspace.panes().to_vec(), panes_before);
            assert_eq!(terminal_pane.read(cx).items_len(), 1);
            assert_eq!(
                workspace.pane_for_kind(&ContentKind::terminal(), cx),
                Some(terminal_pane.clone())
            );
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.toggle_kind_slot(&ContentKind::terminal(), window, cx));
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, _, cx| {
            assert!(!terminal_pane.read(cx).is_collapsed());
            assert_eq!(workspace.panes().to_vec(), panes_before);
            assert_eq!(terminal_pane.read(cx).items_len(), 1);
        });
    }

    #[gpui::test]
    async fn test_files_open_in_the_editor_slot_not_the_focused_panel_slot(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| register_panel_item::<TestPanel>(cx));
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let editor_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let panel_pane = workspace.update_in(cx, |workspace, window, cx| {
            enter_bare_scene(workspace);
            workspace.set_pane_kinds(&editor_pane, vec![ContentKind::editor()], cx);
            let panel_pane = workspace.add_panel_pane(window, cx);
            workspace.set_pane_kinds(&panel_pane, vec![ContentKind::panel("TestPanel")], cx);
            // Focus the panel slot: this is what used to hijack where files opened.
            workspace.set_active_pane(&panel_pane, window, cx);
            panel_pane
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let item = cx.new(|cx| TestItem::new(cx));
            assert!(workspace.add_item_to_center(Box::new(item), window, cx));
        });
        cx.run_until_parked();

        workspace.update_in(cx, |_, _, cx| {
            assert_eq!(
                editor_pane.read(cx).items_len(),
                1,
                "the file must open in the declared editor slot"
            );
            assert_eq!(panel_pane.read(cx).items_len(), 0);
        });
    }

    fn scene_slot(flex: f32, kinds: &[&str], principal: bool) -> settings::SceneNodeContent {
        settings::SceneNodeContent {
            flex: Some(flex),
            kinds: kinds.iter().map(|kind| kind.to_string()).collect(),
            principal,
            ..Default::default()
        }
    }

    fn test_scene(id: &str, children: Vec<settings::SceneNodeContent>) -> settings::SceneContent {
        settings::SceneContent {
            id: id.to_string(),
            name: Some(id.to_string()),
            shortcut: None,
            layout: settings::SceneNodeContent {
                axis: Some(settings::SceneAxis::Horizontal),
                children,
                ..Default::default()
            },
        }
    }

    fn panel_tab_count(workspace: &Workspace, cx: &App) -> usize {
        workspace
            .panes()
            .iter()
            .flat_map(|pane| pane.read(cx).items().map(|item| item.item_id()))
            .filter(|item_id| {
                workspace
                    .panel_items_by_panel
                    .values()
                    .any(|panel_item| panel_item == item_id)
            })
            .count()
    }

    #[gpui::test]
    async fn test_scene_places_panels_in_their_slots(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        cx.update(|cx| register_panel_item::<TestPanel>(cx));
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        set_test_scenes(
            cx,
            vec![test_scene(
                "code",
                vec![
                    scene_slot(0.3, &["TestPanel"], false),
                    scene_slot(0.7, &["Editor"], true),
                ],
            )],
        );

        let editor_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let file = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
            workspace.add_panel(panel, window, cx);
            workspace.toggle_dock(DockPosition::Left, window, cx);
            let file = cx.new(|cx| TestItem::new(cx));
            editor_pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(file.clone()), true, true, None, window, cx);
            });
            workspace.activate_scene("code", window, cx).unwrap();
            file
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, _, cx| {
            assert!(workspace.in_scene());
            assert_eq!(workspace.center.panes().len(), 2);
            assert!(
                workspace.center.panes().contains(&&editor_pane),
                "the pane holding the open file becomes the editor slot"
            );
            assert!(editor_pane.read(cx).index_for_item(&file).is_some());
            assert_eq!(panel_tab_count(workspace, cx), 1);
            assert!(
                !workspace.left_dock.read(cx).is_open(),
                "a scene shows the panel as a tab, never in its dock as well"
            );
        });

        // A panel is a workspace singleton: opening it again reuses its tab.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.open_panel::<TestPanel>(window, cx);
            workspace.toggle_dock(DockPosition::Left, window, cx);
            workspace.toggle_dock(DockPosition::Left, window, cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _, cx| {
            assert_eq!(panel_tab_count(workspace, cx), 1);
            assert!(!workspace.left_dock.read(cx).is_open());
        });
    }

    #[gpui::test]
    async fn test_scene_without_editor_keeps_panels_focus_and_screens_apart(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| register_panel_item::<TestPanel>(cx));
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        set_test_scenes(
            cx,
            vec![test_scene(
                "mobile",
                vec![scene_slot(1.0, &["Terminal"], true)],
            )],
        );
        let open_file = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
            workspace.add_panel(panel, window, cx);
            let open_file = cx.new(|cx| TestItem::new(cx));
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(Box::new(open_file.clone()), true, true, None, window, cx);
            });
            workspace.activate_scene("mobile", window, cx).unwrap();
            open_file
        });
        cx.run_until_parked();

        let (terminal_slot, documents) = workspace.update_in(cx, |workspace, _, cx| {
            let terminal_slot = workspace
                .pane_for_kind(&ContentKind::terminal(), cx)
                .expect("terminal slot");
            let documents = workspace
                .pane_for_kind(&ContentKind::editor(), cx)
                .expect("a scene without an editor gets a documents slot");
            assert!(documents.read(cx).scene_documents);
            assert!(
                documents.read(cx).index_for_item(&open_file).is_some(),
                "files from the previous layout stay open in the documents slot"
            );
            assert!(
                documents.read(cx).is_collapsed(),
                "the scene opens as drawn, with the documents slot hidden"
            );
            assert!(!workspace.active_scene_is_modified(cx));
            (terminal_slot, documents)
        });

        // The files panel is not in the scene: its shortcut opens it on its own side.
        let panel_slot = workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.toggle_panel_focus::<TestPanel>(window, cx));
            let panel_slot = workspace
                .pane_for_kind(&ContentKind::panel("TestPanel"), cx)
                .expect("panel slot");
            assert_eq!(
                workspace.center.panes().first().copied(),
                Some(&panel_slot),
                "a left-dock panel opens at the left border"
            );
            assert!(panel_slot.read(cx).has_focus(window, cx));
            panel_slot
        });

        // Pressing it again hands focus back to the content, not to the panel itself.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
            assert!(!panel_slot.read(cx).has_focus(window, cx));
            assert!(terminal_slot.read(cx).has_focus(window, cx));
        });

        // Hiding the focused panel slot must not leave focus inside it.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
            workspace.toggle_dock(DockPosition::Left, window, cx);
            assert!(panel_slot.read(cx).is_collapsed());
            assert!(!panel_slot.read(cx).has_focus(window, cx));
            assert!(terminal_slot.read(cx).has_focus(window, cx));
        });

        // A file and a screen opened in "the active pane" go to the documents slot, never
        // among the terminals or into the hidden panel slot.
        let layout_before = workspace.update_in(cx, |workspace, window, cx| {
            workspace.set_active_pane(&panel_slot, window, cx);
            let layout_before = workspace.current_scene_layout(cx);
            let file = cx.new(|cx| TestItem::new(cx));
            workspace.add_item_to_center(Box::new(file), window, cx);
            let screen = cx.new(|cx| TestItem::new(cx));
            workspace.add_item_to_active_pane(Box::new(screen), None, true, window, cx);
            layout_before
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _, cx| {
            assert_eq!(terminal_slot.read(cx).items_len(), 0);
            assert_eq!(panel_slot.read(cx).items_len(), 1);
            assert_eq!(documents.read(cx).items_len(), 3);
            assert!(
                !documents.read(cx).is_collapsed(),
                "what was opened is shown"
            );
            assert_eq!(
                workspace.current_scene_layout(cx),
                layout_before,
                "showing the documents slot is not a change to the scene"
            );
        });

        // Views that add straight to the active pane, which is the panel's slot when the
        // agent or the git panel opens a diff, still end up with the documents.
        workspace.update_in(cx, |_, window, cx| {
            let diff = cx.new(|cx| TestItem::new(cx));
            panel_slot.update(cx, |pane, cx| {
                pane.add_item(Box::new(diff), true, true, None, window, cx);
            });
        });
        cx.run_until_parked();
        workspace.update_in(cx, |_, _, cx| {
            assert_eq!(panel_slot.read(cx).items_len(), 1);
            assert_eq!(documents.read(cx).items_len(), 4);
        });

        // Closing the last document hides the slot again and focus goes back.
        workspace.update_in(cx, |_, window, cx| {
            documents.update(cx, |pane, cx| {
                pane.close_all_items(&Default::default(), window, cx)
                    .detach_and_log_err(cx);
            });
        });
        cx.run_until_parked();
        workspace.update_in(cx, |_, window, cx| {
            assert_eq!(documents.read(cx).items_len(), 0);
            assert!(documents.read(cx).is_collapsed());
            assert!(!documents.read(cx).has_focus(window, cx));
        });
    }

    #[gpui::test]
    async fn test_scene_closing_a_panel_tab_keeps_the_panel(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        cx.update(|cx| register_panel_item::<TestPanel>(cx));
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        set_test_scenes(
            cx,
            vec![test_scene(
                "code",
                vec![
                    scene_slot(0.3, &["TestPanel"], false),
                    scene_slot(0.7, &["Editor"], true),
                ],
            )],
        );

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.activate_scene("code", window, cx).unwrap();
            panel
        });
        let panel_id = panel.entity_id();
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.close_panel::<TestPanel>(window, cx);
        });
        cx.run_until_parked();

        // The workspace owns the panel, so closing its tab must not drop the entity:
        // panels like the web preview hold native state that cannot be rebuilt.
        workspace.update_in(cx, |workspace, _, cx| {
            let restored = workspace.panel::<TestPanel>(cx);
            assert_eq!(
                restored.map(|panel| panel.entity_id()),
                Some(panel_id),
                "the panel must survive its tab being closed"
            );
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.open_panel::<TestPanel>(window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, _, cx| {
            assert!(
                workspace.existing_panel_item(panel_id, cx).is_some(),
                "the panel should be back in a pane"
            );
        });
    }

    #[gpui::test]
    async fn test_switching_scenes_keeps_content_and_reuses_panes(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        cx.update(|cx| register_panel_item::<TestPanel>(cx));
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        set_test_scenes(
            cx,
            vec![
                test_scene(
                    "code",
                    vec![
                        scene_slot(0.3, &["TestPanel"], false),
                        scene_slot(0.7, &["Editor"], true),
                    ],
                ),
                // No editor slot and no slot for the panel.
                test_scene("bare", vec![scene_slot(1., &["Terminal"], true)]),
            ],
        );

        let (panel, file) = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            let file = cx.new(|cx| TestItem::new(cx));
            workspace.add_item_to_active_pane(Box::new(file.clone()), None, true, window, cx);
            workspace.activate_scene("code", window, cx).unwrap();
            (panel, file)
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_scene("bare", window, cx).unwrap();
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, _, cx| {
            assert_eq!(
                workspace.center.panes().len(),
                2,
                "the terminal slot and the hidden documents slot"
            );
            let documents = workspace
                .pane_for_kind(&ContentKind::editor(), cx)
                .expect("documents slot");
            assert!(
                documents.read(cx).index_for_item(&file).is_some(),
                "an item without a slot goes to the documents slot, not among the terminals"
            );
            assert!(documents.read(cx).is_collapsed());
            assert_eq!(
                panel_tab_count(workspace, cx),
                0,
                "a panel the scene leaves out loses its tab"
            );
            assert_eq!(
                workspace
                    .panel::<TestPanel>(cx)
                    .map(|panel| panel.entity_id()),
                Some(panel.entity_id()),
                "but stays registered"
            );
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_scene("code", window, cx).unwrap();
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _, cx| {
            assert_eq!(workspace.center.panes().len(), 2);
            assert_eq!(panel_tab_count(workspace, cx), 1);
            let editor_slot = workspace
                .pane_for_kind(&ContentKind::editor(), cx)
                .expect("editor slot");
            assert!(editor_slot.read(cx).index_for_item(&file).is_some());
        });
    }

    #[gpui::test]
    async fn test_exiting_a_scene_returns_to_the_docks(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        cx.update(|cx| register_panel_item::<TestPanel>(cx));
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        set_test_scenes(
            cx,
            vec![test_scene(
                "code",
                vec![
                    scene_slot(0.3, &["TestPanel"], false),
                    scene_slot(0.7, &["Editor"], true),
                ],
            )],
        );

        let file = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
            workspace.add_panel(panel, window, cx);
            workspace.toggle_dock(DockPosition::Left, window, cx);
            let file = cx.new(|cx| TestItem::new(cx));
            workspace.add_item_to_active_pane(Box::new(file.clone()), None, true, window, cx);
            workspace.activate_scene("code", window, cx).unwrap();
            file
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.exit_scene(window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, _, cx| {
            assert!(!workspace.in_scene());
            assert_eq!(workspace.center.panes().len(), 1);
            assert_eq!(panel_tab_count(workspace, cx), 0);
            assert!(
                workspace.left_dock.read(cx).is_open(),
                "the dock open before the scene opens again"
            );
            let pane = workspace.center.first_pane();
            assert!(pane.read(cx).index_for_item(&file).is_some());
            assert!(pane.read(cx).accepts_kinds().is_empty());
            assert!(
                workspace
                    .pane_for_kind(&ContentKind::editor(), cx)
                    .is_none(),
                "nothing routes by kind on the docks"
            );
        });
    }

    #[gpui::test]
    async fn test_closing_the_last_item_keeps_the_slot(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        set_test_scenes(
            cx,
            vec![test_scene(
                "split",
                vec![
                    scene_slot(0.5, &["Editor"], true),
                    scene_slot(0.5, &["Notes"], false),
                ],
            )],
        );

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_scene("split", window, cx).unwrap();
        });
        cx.run_until_parked();

        let (notes_slot, item) = workspace.update_in(cx, |workspace, window, cx| {
            let item = cx.new(|cx| TestItem::new(cx));
            let slot = workspace
                .pane_for_kind(&ContentKind::new("Notes"), cx)
                .expect("notes slot");
            slot.update(cx, |pane, cx| {
                pane.add_item(Box::new(item.clone()), true, true, None, window, cx);
            });
            (slot, item)
        });
        cx.run_until_parked();

        notes_slot
            .update_in(cx, |pane, window, cx| {
                pane.close_item_by_id(item.entity_id(), SaveIntent::Skip, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, _, cx| {
            assert_eq!(workspace.center.panes().len(), 2);
            assert_eq!(
                workspace.pane_for_kind(&ContentKind::new("Notes"), cx),
                Some(notes_slot.clone())
            );
        });
    }

    #[gpui::test]
    async fn test_hidden_slot_stays_hidden_when_its_row_changes(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        set_test_scenes(
            cx,
            vec![test_scene(
                "three",
                vec![
                    scene_slot(0.4, &["Editor"], true),
                    scene_slot(0.3, &["Terminal"], false),
                    scene_slot(0.3, &["Notes"], false),
                ],
            )],
        );

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_scene("three", window, cx).unwrap();
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.toggle_kind_slot(&ContentKind::new("Notes"), window, cx));
            let editor = workspace
                .pane_for_kind(&ContentKind::editor(), cx)
                .expect("editor slot");
            // Splitting resets every flex of the row to 1.
            workspace.split_pane(editor, SplitDirection::Right, window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            let notes = workspace
                .pane_for_kind(&ContentKind::new("Notes"), cx)
                .expect("notes slot");
            let (row_flexes, notes_index) = {
                let Member::Axis(root) = &workspace.center.root else {
                    panic!("expected a row");
                };
                let notes_index = root
                    .members
                    .iter()
                    .position(|member| matches!(member, Member::Pane(pane) if *pane == notes))
                    .expect("notes in the row");
                (root.flexes.clone(), notes_index)
            };
            let flexes = row_flexes.lock().clone();
            let total: f32 = flexes.iter().sum();
            assert!((total - flexes.len() as f32).abs() < 0.001);
            assert_eq!(flexes[notes_index], 0., "the hidden slot gets no space");

            assert!(workspace.toggle_kind_slot(&ContentKind::new("Notes"), window, cx));
            let flexes = row_flexes.lock().clone();
            let total: f32 = flexes.iter().sum();
            assert!((total - flexes.len() as f32).abs() < 0.001);
            assert!(flexes[notes_index] > 0.);
        });
    }

    #[gpui::test]
    async fn test_scene_is_modified_only_by_real_layout_changes(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        set_test_scenes(
            cx,
            vec![test_scene(
                "two",
                vec![
                    scene_slot(0.6, &["Editor"], true),
                    scene_slot(0.4, &["Notes"], false),
                ],
            )],
        );

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_scene("two", window, cx).unwrap();
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(!workspace.active_scene_is_modified(cx));
            // Hiding a slot is a toggle, not a different scene.
            assert!(workspace.toggle_kind_slot(&ContentKind::new("Notes"), window, cx));
            assert!(!workspace.active_scene_is_modified(cx));
            assert!(workspace.toggle_kind_slot(&ContentKind::new("Notes"), window, cx));

            let notes = workspace
                .pane_for_kind(&ContentKind::new("Notes"), cx)
                .expect("notes slot");
            workspace.split_pane(notes, SplitDirection::Down, window, cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.active_scene_is_modified(cx));
            workspace.activate_scene("two", window, cx).unwrap();
            assert!(!workspace.active_scene_is_modified(cx));
        });
    }

    #[gpui::test]
    async fn test_tab_dropped_at_center_edge_spans_every_row(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let (top, bottom, item_id) = workspace.update_in(cx, |workspace, window, cx| {
            let top = workspace.active_pane().clone();
            let first = cx.new(|cx| TestItem::new(cx));
            let second = cx.new(|cx| TestItem::new(cx));
            let item_id = second.item_id();
            workspace.add_item(top.clone(), Box::new(first), None, true, true, window, cx);
            workspace.add_item(top.clone(), Box::new(second), None, true, true, window, cx);
            let bottom = workspace.split_pane(top.clone(), SplitDirection::Down, window, cx);
            (top, bottom, item_id)
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            let column =
                workspace.insert_pane_at_center_edge(SplitDirection::Right, false, window, cx);
            move_item(&top, &column, item_id, 0, true, window, cx);

            let Member::Axis(root) = &workspace.center.root else {
                panic!("expected a split root");
            };
            assert_eq!(root.axis, Axis::Horizontal);
            assert_eq!(root.members.len(), 2);
            let Member::Axis(rows) = &root.members[0] else {
                panic!("the rows must stay together in the first column");
            };
            assert_eq!(rows.axis, Axis::Vertical);
            assert!(matches!(&rows.members[0], Member::Pane(pane) if pane == &top));
            assert!(matches!(&rows.members[1], Member::Pane(pane) if pane == &bottom));
            assert!(matches!(&root.members[1], Member::Pane(pane) if pane == &column));
            assert_eq!(column.read(cx).items_len(), 1);
        });
    }

    #[gpui::test]
    async fn test_scene_menu_reset_discards_layout_changes(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        set_test_scenes(
            cx,
            vec![test_scene(
                "two",
                vec![
                    scene_slot(0.6, &["Editor"], true),
                    scene_slot(0.4, &["Notes"], false),
                ],
            )],
        );
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_scene("two", window, cx).unwrap();
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            let editor = workspace
                .pane_for_kind(&ContentKind::editor(), cx)
                .expect("editor slot");
            workspace.insert_pane_at_center_edge(SplitDirection::Down, false, window, cx);
            workspace.split_pane(editor, SplitDirection::Right, window, cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _, cx| {
            assert!(workspace.active_scene_is_modified(cx));
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.reset_active_scene(window, cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _, cx| {
            assert!(!workspace.active_scene_is_modified(cx));
            assert_eq!(workspace.center.panes().len(), 2);
        });
    }

    #[gpui::test]
    async fn test_item_moved_away_and_back_is_activated_again(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        cx.update(|cx| register_panel_item::<TestPanel>(cx));
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        set_test_scenes(
            cx,
            vec![
                test_scene(
                    "with_panel",
                    vec![
                        scene_slot(0.3, &["TestPanel"], false),
                        scene_slot(0.7, &["Editor"], true),
                    ],
                ),
                test_scene("without_panel", vec![scene_slot(1., &["Editor"], true)]),
            ],
        );

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.activate_scene("with_panel", window, cx).unwrap();
            panel
        });
        cx.run_until_parked();
        assert!(panel.read_with(cx, |panel, _| panel.active));

        workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .activate_scene("without_panel", window, cx)
                .unwrap();
        });
        cx.run_until_parked();
        assert!(!panel.read_with(cx, |panel, _| panel.active));

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_scene("with_panel", window, cx).unwrap();
        });
        cx.run_until_parked();
        assert!(
            panel.read_with(cx, |panel, _| panel.active),
            "a panel shown again must be told it is visible"
        );
    }

    #[gpui::test]
    async fn test_panels(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let (panel_1, panel_2) = workspace.update_in(cx, |workspace, window, cx| {
            let panel_1 = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
            workspace.add_panel(panel_1.clone(), window, cx);
            workspace.toggle_dock(DockPosition::Left, window, cx);
            let panel_2 = cx.new(|cx| TestPanel::new(DockPosition::Right, 101, cx));
            workspace.add_panel(panel_2.clone(), window, cx);
            workspace.toggle_dock(DockPosition::Right, window, cx);

            let left_dock = workspace.left_dock();
            assert_eq!(
                left_dock.read(cx).visible_panel().unwrap().panel_id(),
                panel_1.panel_id()
            );
            assert_eq!(
                workspace.dock_size(&left_dock.read(cx), window, cx),
                Some(px(300.))
            );

            workspace.resize_left_dock(px(1337.), window, cx);
            assert_eq!(
                workspace
                    .right_dock()
                    .read(cx)
                    .visible_panel()
                    .unwrap()
                    .panel_id(),
                panel_2.panel_id(),
            );

            (panel_1, panel_2)
        });

        // Move panel_1 to the right
        panel_1.update_in(cx, |panel_1, window, cx| {
            panel_1.set_position(DockPosition::Right, window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            // Since panel_1 was visible on the left, it should now be visible now that it's been moved to the right.
            // Since it was the only panel on the left, the left dock should now be closed.
            assert!(!workspace.left_dock().read(cx).is_open());
            assert!(workspace.left_dock().read(cx).visible_panel().is_none());
            let right_dock = workspace.right_dock();
            assert_eq!(
                right_dock.read(cx).visible_panel().unwrap().panel_id(),
                panel_1.panel_id()
            );
            // The right dock keeps one width across its tabs, so the panel arriving there
            // takes the dock's width instead of the one it had on the left.
            assert_eq!(
                right_dock
                    .read(cx)
                    .active_panel_size()
                    .unwrap()
                    .size
                    .unwrap(),
                px(300.)
            );

            // Now we move panel_2 to the left
            panel_2.set_position(DockPosition::Left, window, cx);
        });

        workspace.update(cx, |workspace, cx| {
            // Since panel_2 was not visible on the right, we don't open the left dock.
            assert!(!workspace.left_dock().read(cx).is_open());
            // And the right dock is unaffected in its displaying of panel_1
            assert!(workspace.right_dock().read(cx).is_open());
            assert_eq!(
                workspace
                    .right_dock()
                    .read(cx)
                    .visible_panel()
                    .unwrap()
                    .panel_id(),
                panel_1.panel_id(),
            );
        });

        // Move panel_1 back to the left
        panel_1.update_in(cx, |panel_1, window, cx| {
            panel_1.set_position(DockPosition::Left, window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            // Since panel_1 was visible on the right, we open the left dock and make panel_1 active.
            let left_dock = workspace.left_dock();
            assert!(left_dock.read(cx).is_open());
            assert_eq!(
                left_dock.read(cx).visible_panel().unwrap().panel_id(),
                panel_1.panel_id()
            );
            // It brings back the width it had in the right dock.
            assert_eq!(
                workspace.dock_size(&left_dock.read(cx), window, cx),
                Some(px(300.))
            );
            // And the right dock should be closed as it no longer has any panels.
            assert!(!workspace.right_dock().read(cx).is_open());

            // Now we move panel_1 to the bottom
            panel_1.set_position(DockPosition::Bottom, window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            // Since panel_1 was visible on the left, we close the left dock.
            assert!(!workspace.left_dock().read(cx).is_open());
            // The bottom dock is sized based on the panel's default size,
            // since the panel orientation changed from vertical to horizontal.
            let bottom_dock = workspace.bottom_dock();
            assert_eq!(
                workspace.dock_size(&bottom_dock.read(cx), window, cx),
                Some(px(300.))
            );
            // Close bottom dock and move panel_1 back to the left.
            bottom_dock.update(cx, |bottom_dock, cx| {
                bottom_dock.set_open(false, window, cx)
            });
            panel_1.set_position(DockPosition::Left, window, cx);
        });

        // Emit activated event on panel 1
        panel_1.update(cx, |_, cx| cx.emit(PanelEvent::Activate));

        // Now the left dock is open and panel_1 is active and focused.
        workspace.update_in(cx, |workspace, window, cx| {
            let left_dock = workspace.left_dock();
            assert!(left_dock.read(cx).is_open());
            assert_eq!(
                left_dock.read(cx).visible_panel().unwrap().panel_id(),
                panel_1.panel_id(),
            );
            assert!(panel_1.focus_handle(cx).is_focused(window));
        });

        // Emit closed event on panel 2, which is not active
        panel_2.update(cx, |_, cx| cx.emit(PanelEvent::Close));

        // Wo don't close the left dock, because panel_2 wasn't the active panel
        workspace.update(cx, |workspace, cx| {
            let left_dock = workspace.left_dock();
            assert!(left_dock.read(cx).is_open());
            assert_eq!(
                left_dock.read(cx).visible_panel().unwrap().panel_id(),
                panel_1.panel_id(),
            );
        });

        // Emitting a ZoomIn event shows the panel as zoomed.
        panel_1.update(cx, |_, cx| cx.emit(PanelEvent::ZoomIn));
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.zoomed, Some(panel_1.to_any().downgrade()));
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Left));
        });

        // Move panel to another dock while it is zoomed
        panel_1.update_in(cx, |panel, window, cx| {
            panel.set_position(DockPosition::Right, window, cx)
        });
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.zoomed, Some(panel_1.to_any().downgrade()));

            assert_eq!(workspace.zoomed_position, Some(DockPosition::Right));
        });

        // This is a helper for getting a:
        // - valid focus on an element,
        // - that isn't a part of the panes and panels system of the Workspace,
        // - and doesn't trigger the 'on_focus_lost' API.
        let focus_other_view = {
            let workspace = workspace.clone();
            move |cx: &mut VisualTestContext| {
                workspace.update_in(cx, |workspace, window, cx| {
                    if workspace.active_modal::<TestModal>(cx).is_some() {
                        workspace.toggle_modal(window, cx, TestModal::new);
                        workspace.toggle_modal(window, cx, TestModal::new);
                    } else {
                        workspace.toggle_modal(window, cx, TestModal::new);
                    }
                })
            }
        };

        // If focus is transferred to another view that's not a panel or another pane, we still show
        // the panel as zoomed.
        focus_other_view(cx);
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.zoomed, Some(panel_1.to_any().downgrade()));
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Right));
        });

        // If focus is transferred elsewhere in the workspace, the panel is no longer zoomed.
        workspace.update_in(cx, |_workspace, window, cx| {
            cx.focus_self(window);
        });
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.zoomed, None);
            assert_eq!(workspace.zoomed_position, None);
        });

        // If focus is transferred again to another view that's not a panel or a pane, we won't
        // show the panel as zoomed because it wasn't zoomed before.
        focus_other_view(cx);
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.zoomed, None);
            assert_eq!(workspace.zoomed_position, None);
        });

        // When the panel is activated, it is zoomed again.
        cx.dispatch_action(ToggleRightDock);
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.zoomed, Some(panel_1.to_any().downgrade()));
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Right));
        });

        // Emitting a ZoomOut event unzooms the panel.
        panel_1.update(cx, |_, cx| cx.emit(PanelEvent::ZoomOut));
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.zoomed, None);
            assert_eq!(workspace.zoomed_position, None);
        });

        // Emit closed event on panel 1, which is active
        panel_1.update(cx, |_, cx| cx.emit(PanelEvent::Close));

        // Now the left dock is closed, because panel_1 was the active panel
        workspace.update(cx, |workspace, cx| {
            let right_dock = workspace.right_dock();
            assert!(!right_dock.read(cx).is_open());
        });
    }

    #[gpui::test]
    async fn test_dock_panel_activation(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
            multi_workspace.workspace().clone()
        });

        // Create two test panels, adding them both to the same dock so that we
        // can later assert that emitting a `PanelEvent::Activate` on one panel
        // does not end up transitively activating the other when the dock is
        // re-opened.
        let (panel_a, panel_b) = workspace.update_in(cx, |workspace, window, cx| {
            let panel_a = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 0, cx));
            let panel_b = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 1, cx));
            workspace.add_panel(panel_a.clone(), window, cx);
            workspace.add_panel(panel_b.clone(), window, cx);
            (panel_a, panel_b)
        });

        panel_a.update(cx, |_, cx| cx.emit(PanelEvent::Activate));
        workspace.read_with(cx, |workspace, cx| {
            let dock = workspace.bottom_dock().read(cx);
            assert!(dock.is_open(),);
            assert_eq!(dock.visible_panel().unwrap().panel_id(), panel_a.panel_id(),);
        });

        panel_a.update(cx, |_, cx| cx.emit(PanelEvent::Close));
        workspace.read_with(cx, |workspace, cx| {
            let dock = workspace.bottom_dock().read(cx);
            assert!(!dock.is_open(),);
            assert_eq!(dock.active_panel().unwrap().panel_id(), panel_a.panel_id(),);
        });

        // Ensure that [`TestPanel::activation_history`] is cleared before we
        // emit events from Panel B, so we can ensure it's still empty
        // afterwards.
        panel_a.update(cx, |panel, _| {
            assert!(!panel.active);
            panel.activation_history.clear();
        });

        panel_b.update(cx, |_, cx| cx.emit(PanelEvent::Activate));
        workspace.update_in(cx, |workspace, window, cx| {
            let dock = workspace.bottom_dock().read(cx);
            assert!(dock.is_open());
            assert!(panel_b.read(cx).active);
            assert!(panel_b.focus_handle(cx).is_focused(window));
            assert!(!panel_a.read(cx).active);
            assert_eq!(dock.visible_panel().unwrap().panel_id(), panel_b.panel_id());

            assert!(
                !panel_a.read(cx).activation_history.contains(&true),
                "activating Panel B should not transiently activate Panel A"
            );
        });
    }

    #[gpui::test]
    async fn test_zoomed_panel_stays_open_when_focus_is_lost(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.toggle_dock(DockPosition::Right, window, cx);
            panel
        });
        cx.executor().run_until_parked();

        panel.update(cx, |_, cx| cx.emit(PanelEvent::ZoomIn));
        cx.executor().run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Right));
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        cx.update(|window, cx| window.blur(cx));
        cx.executor().run_until_parked();
        workspace.update(cx, |_, cx| cx.notify());
        cx.executor().run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Right));
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });
    }

    #[gpui::test]
    async fn test_zoomed_bottom_dock_stays_beside_focused_side_dock(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let (bottom_panel, left_panel) = workspace.update_in(cx, |workspace, window, cx| {
            let bottom_panel = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 100, cx));
            let left_panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 101, cx));
            workspace.add_panel(bottom_panel.clone(), window, cx);
            workspace.add_panel(left_panel.clone(), window, cx);
            workspace.toggle_dock(DockPosition::Left, window, cx);
            workspace.toggle_dock(DockPosition::Bottom, window, cx);
            (bottom_panel, left_panel)
        });
        cx.executor().run_until_parked();

        bottom_panel.update(cx, |_, cx| cx.emit(PanelEvent::ZoomIn));
        cx.executor().run_until_parked();
        workspace.update_in(cx, |workspace, _, cx| {
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Bottom));
            assert!(workspace.bottom_dock_zoomed_inline(cx));
        });

        cx.update(|window, cx| window.focus(&left_panel.read(cx).focus_handle(cx), cx));
        cx.executor().run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.left_dock().read(cx).is_open());
            assert!(workspace.bottom_dock().read(cx).is_open());
            assert!(bottom_panel.is_zoomed(window, cx));
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Bottom));
        });

        // The editor is hidden behind the zoomed dock, so focusing it takes the dock away.
        workspace.update_in(cx, |workspace, window, cx| {
            let pane = workspace.active_pane().clone();
            window.focus(&pane.focus_handle(cx), cx);
        });
        cx.executor().run_until_parked();

        workspace.update_in(cx, |workspace, _, cx| {
            assert!(!workspace.bottom_dock().read(cx).is_open());
            assert_eq!(workspace.zoomed_position, None);
        });
    }

    #[gpui::test]
    async fn test_focus_restores_to_panel_when_focused_child_is_removed(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel =
                cx.new(|cx| TestPanel::new_with_activation_child(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.toggle_dock(DockPosition::Right, window, cx);
            panel
        });
        cx.executor().run_until_parked();

        workspace.update_in(cx, |_workspace, window, cx| {
            assert!(
                panel
                    .read(cx)
                    .activation_focus_handle
                    .as_ref()
                    .unwrap()
                    .is_focused(window)
            );
        });

        panel.update(cx, |panel, cx| {
            panel.activation_focus_handle = None;
            cx.notify();
        });
        cx.executor().run_until_parked();
        workspace.update(cx, |_, cx| cx.notify());
        cx.executor().run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
            assert!(
                !workspace
                    .active_pane()
                    .read(cx)
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            );
        });
    }

    #[gpui::test]
    async fn test_no_save_prompt_when_multi_buffer_dirty_items_closed(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let dirty_regular_buffer = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_label("1.txt")
                .with_project_items(&[dirty_project_item(1, "1.txt", cx)])
        });
        let dirty_regular_buffer_2 = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_label("2.txt")
                .with_project_items(&[dirty_project_item(2, "2.txt", cx)])
        });
        let dirty_multi_buffer_with_both = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_buffer_kind(ItemBufferKind::Multibuffer)
                .with_label("Fake Project Search")
                .with_project_items(&[
                    dirty_regular_buffer.read(cx).project_items[0].clone(),
                    dirty_regular_buffer_2.read(cx).project_items[0].clone(),
                ])
        });
        let multi_buffer_with_both_files_id = dirty_multi_buffer_with_both.item_id();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item(
                pane.clone(),
                Box::new(dirty_regular_buffer.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
            workspace.add_item(
                pane.clone(),
                Box::new(dirty_regular_buffer_2.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
            workspace.add_item(
                pane.clone(),
                Box::new(dirty_multi_buffer_with_both.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
        });

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(2, true, true, window, cx);
            assert_eq!(
                pane.active_item().unwrap().item_id(),
                multi_buffer_with_both_files_id,
                "Should select the multi buffer in the pane"
            );
        });
        let close_all_but_multi_buffer_task = pane.update_in(cx, |pane, window, cx| {
            pane.close_other_items(
                &CloseOtherItems {
                    save_intent: Some(SaveIntent::Save),
                    close_pinned: true,
                },
                None,
                window,
                cx,
            )
        });
        cx.background_executor.run_until_parked();
        assert!(!cx.has_pending_prompt());
        close_all_but_multi_buffer_task
            .await
            .expect("Closing all buffers but the multi buffer failed");
        pane.update(cx, |pane, cx| {
            assert_eq!(dirty_regular_buffer.read(cx).save_count, 1);
            assert_eq!(dirty_multi_buffer_with_both.read(cx).save_count, 0);
            assert_eq!(dirty_regular_buffer_2.read(cx).save_count, 1);
            assert_eq!(pane.items_len(), 1);
            assert_eq!(
                pane.active_item().unwrap().item_id(),
                multi_buffer_with_both_files_id,
                "Should have only the multi buffer left in the pane"
            );
            assert!(
                dirty_multi_buffer_with_both.read(cx).is_dirty,
                "The multi buffer containing the unsaved buffer should still be dirty"
            );
        });

        dirty_regular_buffer.update(cx, |buffer, cx| {
            buffer.project_items[0].update(cx, |pi, _| pi.is_dirty = true)
        });

        let close_multi_buffer_task = pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: Some(SaveIntent::Close),
                    close_pinned: false,
                },
                window,
                cx,
            )
        });
        cx.background_executor.run_until_parked();
        assert!(
            cx.has_pending_prompt(),
            "Dirty multi buffer should prompt a save dialog"
        );
        cx.simulate_prompt_answer("Save");
        cx.background_executor.run_until_parked();
        close_multi_buffer_task
            .await
            .expect("Closing the multi buffer failed");
        pane.update(cx, |pane, cx| {
            assert_eq!(
                dirty_multi_buffer_with_both.read(cx).save_count,
                1,
                "Multi buffer item should get be saved"
            );
            // Test impl does not save inner items, so we do not assert them
            assert_eq!(
                pane.items_len(),
                0,
                "No more items should be left in the pane"
            );
            assert!(pane.active_item().is_none());
        });
    }

    #[gpui::test]
    async fn test_save_prompt_when_dirty_multi_buffer_closed_with_some_of_its_dirty_items_not_present_in_the_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let dirty_regular_buffer = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_label("1.txt")
                .with_project_items(&[dirty_project_item(1, "1.txt", cx)])
        });
        let dirty_regular_buffer_2 = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_label("2.txt")
                .with_project_items(&[dirty_project_item(2, "2.txt", cx)])
        });
        let clear_regular_buffer = cx.new(|cx| {
            TestItem::new(cx)
                .with_label("3.txt")
                .with_project_items(&[TestProjectItem::new(3, "3.txt", cx)])
        });

        let dirty_multi_buffer_with_both = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_buffer_kind(ItemBufferKind::Multibuffer)
                .with_label("Fake Project Search")
                .with_project_items(&[
                    dirty_regular_buffer.read(cx).project_items[0].clone(),
                    dirty_regular_buffer_2.read(cx).project_items[0].clone(),
                    clear_regular_buffer.read(cx).project_items[0].clone(),
                ])
        });
        let multi_buffer_with_both_files_id = dirty_multi_buffer_with_both.item_id();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item(
                pane.clone(),
                Box::new(dirty_regular_buffer.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
            workspace.add_item(
                pane.clone(),
                Box::new(dirty_multi_buffer_with_both.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
        });

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(1, true, true, window, cx);
            assert_eq!(
                pane.active_item().unwrap().item_id(),
                multi_buffer_with_both_files_id,
                "Should select the multi buffer in the pane"
            );
        });
        let _close_multi_buffer_task = pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        });
        cx.background_executor.run_until_parked();
        assert!(
            cx.has_pending_prompt(),
            "With one dirty item from the multi buffer not being in the pane, a save prompt should be shown"
        );
    }

    /// Tests that when `close_on_file_delete` is enabled, files are automatically
    /// closed when they are deleted from disk.
    #[gpui::test]
    async fn test_close_on_disk_deletion_enabled(cx: &mut TestAppContext) {
        init_test(cx);

        // Enable the close_on_disk_deletion setting
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.close_on_file_delete = Some(true);
            });
        });

        let fs = FakeFs::new(cx.background_executor.clone());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Create a test item that simulates a file
        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_label("test.txt")
                .with_project_items(&[TestProjectItem::new(1, "test.txt", cx)])
        });

        // Add item to workspace
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item(
                pane.clone(),
                Box::new(item.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
        });

        // Verify the item is in the pane
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.items().count(), 1);
        });

        // Simulate file deletion by setting the item's deleted state
        item.update(cx, |item, _| {
            item.set_has_deleted_file(true);
        });

        // Emit UpdateTab event to trigger the close behavior
        cx.run_until_parked();
        item.update(cx, |_, cx| {
            cx.emit(ItemEvent::UpdateTab);
        });

        // Allow the close operation to complete
        cx.run_until_parked();

        // Verify the item was automatically closed
        pane.read_with(cx, |pane, _| {
            assert_eq!(
                pane.items().count(),
                0,
                "Item should be automatically closed when file is deleted"
            );
        });
    }

    /// Tests that when `close_on_file_delete` is disabled (default), files remain
    /// open with a strikethrough when they are deleted from disk.
    #[gpui::test]
    async fn test_close_on_disk_deletion_disabled(cx: &mut TestAppContext) {
        init_test(cx);

        // Ensure close_on_disk_deletion is disabled (default)
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.close_on_file_delete = Some(false);
            });
        });

        let fs = FakeFs::new(cx.background_executor.clone());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Create a test item that simulates a file
        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_label("test.txt")
                .with_project_items(&[TestProjectItem::new(1, "test.txt", cx)])
        });

        // Add item to workspace
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item(
                pane.clone(),
                Box::new(item.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
        });

        // Verify the item is in the pane
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.items().count(), 1);
        });

        // Simulate file deletion
        item.update(cx, |item, _| {
            item.set_has_deleted_file(true);
        });

        // Emit UpdateTab event
        cx.run_until_parked();
        item.update(cx, |_, cx| {
            cx.emit(ItemEvent::UpdateTab);
        });

        // Allow any potential close operation to complete
        cx.run_until_parked();

        // Verify the item remains open (with strikethrough)
        pane.read_with(cx, |pane, _| {
            assert_eq!(
                pane.items().count(),
                1,
                "Item should remain open when close_on_disk_deletion is disabled"
            );
        });

        // Verify the item shows as deleted
        item.read_with(cx, |item, _| {
            assert!(
                item.has_deleted_file,
                "Item should be marked as having deleted file"
            );
        });
    }

    /// Tests that dirty files are not automatically closed when deleted from disk,
    /// even when `close_on_file_delete` is enabled. This ensures users don't lose
    /// unsaved changes without being prompted.
    #[gpui::test]
    async fn test_close_on_disk_deletion_with_dirty_file(cx: &mut TestAppContext) {
        init_test(cx);

        // Enable the close_on_file_delete setting
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.close_on_file_delete = Some(true);
            });
        });

        let fs = FakeFs::new(cx.background_executor.clone());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Create a dirty test item
        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_label("test.txt")
                .with_project_items(&[TestProjectItem::new(1, "test.txt", cx)])
        });

        // Add item to workspace
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item(
                pane.clone(),
                Box::new(item.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
        });

        // Simulate file deletion
        item.update(cx, |item, _| {
            item.set_has_deleted_file(true);
        });

        // Emit UpdateTab event to trigger the close behavior
        cx.run_until_parked();
        item.update(cx, |_, cx| {
            cx.emit(ItemEvent::UpdateTab);
        });

        // Allow any potential close operation to complete
        cx.run_until_parked();

        // Verify the item remains open (dirty files are not auto-closed)
        pane.read_with(cx, |pane, _| {
            assert_eq!(
                pane.items().count(),
                1,
                "Dirty items should not be automatically closed even when file is deleted"
            );
        });

        // Verify the item is marked as deleted and still dirty
        item.read_with(cx, |item, _| {
            assert!(
                item.has_deleted_file,
                "Item should be marked as having deleted file"
            );
            assert!(item.is_dirty, "Item should still be dirty");
        });
    }

    /// Tests that navigation history is cleaned up when files are auto-closed
    /// due to deletion from disk.
    #[gpui::test]
    async fn test_close_on_disk_deletion_cleans_navigation_history(cx: &mut TestAppContext) {
        init_test(cx);

        // Enable the close_on_file_delete setting
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.close_on_file_delete = Some(true);
            });
        });

        let fs = FakeFs::new(cx.background_executor.clone());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Create test items
        let item1 = cx.new(|cx| {
            TestItem::new(cx)
                .with_label("test1.txt")
                .with_project_items(&[TestProjectItem::new(1, "test1.txt", cx)])
        });
        let item1_id = item1.item_id();

        let item2 = cx.new(|cx| {
            TestItem::new(cx)
                .with_label("test2.txt")
                .with_project_items(&[TestProjectItem::new(2, "test2.txt", cx)])
        });

        // Add items to workspace
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item(
                pane.clone(),
                Box::new(item1.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
            workspace.add_item(
                pane.clone(),
                Box::new(item2.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
        });

        // Activate item1 to ensure it gets navigation entries
        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(0, true, true, window, cx);
        });

        // Switch to item2 and back to create navigation history
        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(1, true, true, window, cx);
        });
        cx.run_until_parked();

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(0, true, true, window, cx);
        });
        cx.run_until_parked();

        // Simulate file deletion for item1
        item1.update(cx, |item, _| {
            item.set_has_deleted_file(true);
        });

        // Emit UpdateTab event to trigger the close behavior
        item1.update(cx, |_, cx| {
            cx.emit(ItemEvent::UpdateTab);
        });
        cx.run_until_parked();

        // Verify item1 was closed
        pane.read_with(cx, |pane, _| {
            assert_eq!(
                pane.items().count(),
                1,
                "Should have 1 item remaining after auto-close"
            );
        });

        // Check navigation history after close
        let has_item = pane.read_with(cx, |pane, cx| {
            let mut has_item = false;
            pane.nav_history().for_each_entry(cx, &mut |entry, _| {
                if entry.item.id() == item1_id {
                    has_item = true;
                }
            });
            has_item
        });

        assert!(
            !has_item,
            "Navigation history should not contain closed item entries"
        );
    }

    #[gpui::test]
    async fn test_reopen_closed_item_skips_items_without_paths(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());

        let project = Project::test(fs, [], cx).await;

        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let reopenable_item = cx.new(TestItem::new);

        let active_item = cx.new(TestItem::new);
        let unreopenable_item = cx.new(TestItem::new);

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(
                Box::new(reopenable_item.clone()),
                None,
                true,
                window,
                cx,
            );
            workspace.add_item_to_active_pane(
                Box::new(active_item.clone()),
                None,
                true,
                window,
                cx,
            );
        });

        pane.update(cx, |pane, _| {
            pane.nav_history_mut().set_mode(NavigationMode::ClosingItem);
        });

        reopenable_item.update_in(cx, |item, window, cx| {
            item.deactivated(window, cx);
        });

        pane.update(cx, |pane, _| {
            pane.nav_history_mut().set_mode(NavigationMode::Normal);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(
                Box::new(unreopenable_item.clone()),
                None,
                true,
                window,
                cx,
            );
        });

        pane.update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(unreopenable_item.item_id(), SaveIntent::Skip, window, cx)
                .detach_and_log_err(cx);
        });

        cx.run_until_parked();

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.reopen_closed_item(window, cx)
            })
            .await
            .unwrap();

        pane.read_with(cx, |pane, _| {
            assert_eq!(
                pane.active_item().unwrap().item_id(),
                reopenable_item.item_id()
            );
        });
    }

    #[gpui::test]
    async fn test_no_save_prompt_when_dirty_multi_buffer_closed_with_all_of_its_dirty_items_present_in_the_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let dirty_regular_buffer = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_label("1.txt")
                .with_project_items(&[dirty_project_item(1, "1.txt", cx)])
        });
        let dirty_regular_buffer_2 = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_label("2.txt")
                .with_project_items(&[dirty_project_item(2, "2.txt", cx)])
        });
        let clear_regular_buffer = cx.new(|cx| {
            TestItem::new(cx)
                .with_label("3.txt")
                .with_project_items(&[TestProjectItem::new(3, "3.txt", cx)])
        });

        let dirty_multi_buffer = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_buffer_kind(ItemBufferKind::Multibuffer)
                .with_label("Fake Project Search")
                .with_project_items(&[
                    dirty_regular_buffer.read(cx).project_items[0].clone(),
                    dirty_regular_buffer_2.read(cx).project_items[0].clone(),
                    clear_regular_buffer.read(cx).project_items[0].clone(),
                ])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item(
                pane.clone(),
                Box::new(dirty_regular_buffer.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
            workspace.add_item(
                pane.clone(),
                Box::new(dirty_regular_buffer_2.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
            workspace.add_item(
                pane.clone(),
                Box::new(dirty_multi_buffer.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
        });

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(2, true, true, window, cx);
            assert_eq!(
                pane.active_item().unwrap().item_id(),
                dirty_multi_buffer.item_id(),
                "Should select the multi buffer in the pane"
            );
        });
        let close_multi_buffer_task = pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        });
        cx.background_executor.run_until_parked();
        assert!(
            !cx.has_pending_prompt(),
            "All dirty items from the multi buffer are in the pane still, no save prompts should be shown"
        );
        close_multi_buffer_task
            .await
            .expect("Closing multi buffer failed");
        pane.update(cx, |pane, cx| {
            assert_eq!(dirty_regular_buffer.read(cx).save_count, 0);
            assert_eq!(dirty_multi_buffer.read(cx).save_count, 0);
            assert_eq!(dirty_regular_buffer_2.read(cx).save_count, 0);
            assert_eq!(
                pane.items()
                    .map(|item| item.item_id())
                    .sorted()
                    .collect::<Vec<_>>(),
                vec![
                    dirty_regular_buffer.item_id(),
                    dirty_regular_buffer_2.item_id(),
                ],
                "Should have no multi buffer left in the pane"
            );
            assert!(dirty_regular_buffer.read(cx).is_dirty);
            assert!(dirty_regular_buffer_2.read(cx).is_dirty);
        });
    }

    #[gpui::test]
    async fn test_move_focused_panel_to_next_position(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        // Add a new panel to the right dock, opening the dock and setting the
        // focus to the new panel.
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);

            workspace
                .right_dock()
                .update(cx, |right_dock, cx| right_dock.set_open(true, window, cx));

            workspace.toggle_panel_focus::<TestPanel>(window, cx);

            panel
        });

        // Dispatch the `MoveFocusedPanelToNextPosition` action, moving the
        // panel to the next valid position which, in this case, is the left
        // dock.
        cx.dispatch_action(MoveFocusedPanelToNextPosition);
        workspace.update(cx, |workspace, cx| {
            assert!(workspace.left_dock().read(cx).is_open());
            assert_eq!(panel.read(cx).position, DockPosition::Left);
        });

        // Dispatch the `MoveFocusedPanelToNextPosition` action, moving the
        // panel to the next valid position which, in this case, is the bottom
        // dock.
        cx.dispatch_action(MoveFocusedPanelToNextPosition);
        workspace.update(cx, |workspace, cx| {
            assert!(workspace.bottom_dock().read(cx).is_open());
            assert_eq!(panel.read(cx).position, DockPosition::Bottom);
        });

        // Dispatch the `MoveFocusedPanelToNextPosition` action again, this time
        // around moving the panel to its initial position, the right dock.
        cx.dispatch_action(MoveFocusedPanelToNextPosition);
        workspace.update(cx, |workspace, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert_eq!(panel.read(cx).position, DockPosition::Right);
        });

        // Remove focus from the panel, ensuring that, if the panel is not
        // focused, the `MoveFocusedPanelToNextPosition` action does not update
        // the panel's position, so the panel is still in the right dock.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        cx.dispatch_action(MoveFocusedPanelToNextPosition);
        workspace.update(cx, |workspace, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert_eq!(panel.read(cx).position, DockPosition::Right);
        });
    }

    #[gpui::test]
    async fn test_active_pane_updates_to_focus_target_on_removal(cx: &mut TestAppContext) {
        assert_active_pane_is_replaced_after_removal(cx, true).await;
    }

    #[gpui::test]
    async fn test_active_pane_updates_to_fallback_on_removal(cx: &mut TestAppContext) {
        assert_active_pane_is_replaced_after_removal(cx, false).await;
    }

    async fn assert_active_pane_is_replaced_after_removal(
        cx: &mut TestAppContext,
        use_focus_target: bool,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        workspace.update_in(cx, |workspace, window, cx| {
            let first_pane = workspace.active_pane().clone();
            let second_pane =
                workspace.split_pane(first_pane.clone(), SplitDirection::Right, window, cx);
            workspace.set_active_pane(&second_pane, window, cx);

            let focus_target = use_focus_target.then(|| first_pane.clone());
            workspace.remove_pane(second_pane, focus_target, window, cx);

            assert_eq!(workspace.active_pane(), &first_pane);
            assert!(
                workspace
                    .panes()
                    .iter()
                    .any(|pane| pane == workspace.active_pane()),
                "active pane should be one of the remaining workspace panes"
            );
        });
    }

    #[gpui::test]
    async fn test_moving_items_create_panes(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let item_1 = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "first.txt", cx)])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item_1), None, true, window, cx);
            workspace.move_item_to_pane_in_direction(
                &MoveItemToPaneInDirection {
                    direction: SplitDirection::Right,
                    focus: true,
                    clone: false,
                },
                window,
                cx,
            );
            workspace.move_item_to_pane_at_index(
                &MoveItemToPane {
                    destination: 3,
                    focus: true,
                    clone: false,
                },
                window,
                cx,
            );

            assert_eq!(workspace.panes.len(), 1, "No new panes were created");
            assert_eq!(
                pane_items_paths(&workspace.active_pane, cx),
                vec!["first.txt".to_string()],
                "Single item was not moved anywhere"
            );
        });

        let item_2 = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(2, "second.txt", cx)])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item_2), None, true, window, cx);
            assert_eq!(
                pane_items_paths(&workspace.panes[0], cx),
                vec!["first.txt".to_string(), "second.txt".to_string()],
            );
            workspace.move_item_to_pane_in_direction(
                &MoveItemToPaneInDirection {
                    direction: SplitDirection::Right,
                    focus: true,
                    clone: false,
                },
                window,
                cx,
            );

            assert_eq!(workspace.panes.len(), 2, "A new pane should be created");
            assert_eq!(
                pane_items_paths(&workspace.panes[0], cx),
                vec!["first.txt".to_string()],
                "After moving, one item should be left in the original pane"
            );
            assert_eq!(
                pane_items_paths(&workspace.panes[1], cx),
                vec!["second.txt".to_string()],
                "New item should have been moved to the new pane"
            );
        });

        let item_3 = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(3, "third.txt", cx)])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            let original_pane = workspace.panes[0].clone();
            workspace.set_active_pane(&original_pane, window, cx);
            workspace.add_item_to_active_pane(Box::new(item_3), None, true, window, cx);
            assert_eq!(workspace.panes.len(), 2, "No new panes were created");
            assert_eq!(
                pane_items_paths(&workspace.active_pane, cx),
                vec!["first.txt".to_string(), "third.txt".to_string()],
                "New pane should be ready to move one item out"
            );

            workspace.move_item_to_pane_at_index(
                &MoveItemToPane {
                    destination: 3,
                    focus: true,
                    clone: false,
                },
                window,
                cx,
            );
            assert_eq!(workspace.panes.len(), 3, "A new pane should be created");
            assert_eq!(
                pane_items_paths(&workspace.active_pane, cx),
                vec!["first.txt".to_string()],
                "After moving, one item should be left in the original pane"
            );
            assert_eq!(
                pane_items_paths(&workspace.panes[1], cx),
                vec!["second.txt".to_string()],
                "Previously created pane should be unchanged"
            );
            assert_eq!(
                pane_items_paths(&workspace.panes[2], cx),
                vec!["third.txt".to_string()],
                "New item should have been moved to the new pane"
            );
        });
    }

    #[gpui::test]
    async fn test_moving_items_can_clone_panes(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let item_1 = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "first.txt", cx)])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item_1), None, true, window, cx);
            workspace.move_item_to_pane_in_direction(
                &MoveItemToPaneInDirection {
                    direction: SplitDirection::Right,
                    focus: true,
                    clone: true,
                },
                window,
                cx,
            );
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.move_item_to_pane_at_index(
                &MoveItemToPane {
                    destination: 3,
                    focus: true,
                    clone: true,
                },
                window,
                cx,
            );
        });
        cx.run_until_parked();

        workspace.update(cx, |workspace, cx| {
            assert_eq!(workspace.panes.len(), 3, "Two new panes were created");
            for pane in workspace.panes() {
                assert_eq!(
                    pane_items_paths(pane, cx),
                    vec!["first.txt".to_string()],
                    "Single item exists in all panes"
                );
            }
        });

        // verify that the active pane has been updated after waiting for the
        // pane focus event to fire and resolve
        workspace.read_with(cx, |workspace, _app| {
            assert_eq!(
                workspace.active_pane(),
                &workspace.panes[2],
                "The third pane should be the active one: {:?}",
                workspace.panes
            );
        })
    }

    #[gpui::test]
    async fn test_close_item_in_all_panes(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "test.txt": "" })).await;

        let project = Project::test(fs, ["root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        // Add item to pane A with project path
        let item_a = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "test.txt", cx)])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item_a.clone()), None, true, window, cx)
        });

        // Split to create pane B
        let pane_b = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane_a.clone(), SplitDirection::Right, window, cx)
        });

        // Add item with SAME project path to pane B, and pin it
        let item_b = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "test.txt", cx)])
        });
        pane_b.update_in(cx, |pane, window, cx| {
            pane.add_item(Box::new(item_b.clone()), true, true, None, window, cx);
            pane.set_pinned_count(1);
        });

        assert_eq!(pane_a.read_with(cx, |pane, _| pane.items_len()), 1);
        assert_eq!(pane_b.read_with(cx, |pane, _| pane.items_len()), 1);

        // close_pinned: false should only close the unpinned copy
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.close_item_in_all_panes(
                &CloseItemInAllPanes {
                    save_intent: Some(SaveIntent::Close),
                    close_pinned: false,
                },
                window,
                cx,
            )
        });
        cx.executor().run_until_parked();

        let item_count_a = pane_a.read_with(cx, |pane, _| pane.items_len());
        let item_count_b = pane_b.read_with(cx, |pane, _| pane.items_len());
        assert_eq!(item_count_a, 0, "Unpinned item in pane A should be closed");
        assert_eq!(item_count_b, 1, "Pinned item in pane B should remain");

        // Split again, seeing as closing the previous item also closed its
        // pane, so only pane remains, which does not allow us to properly test
        // that both items close when `close_pinned: true`.
        let pane_c = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane_b.clone(), SplitDirection::Right, window, cx)
        });

        // Add an item with the same project path to pane C so that
        // close_item_in_all_panes can determine what to close across all panes
        // (it reads the active item from the active pane, and split_pane
        // creates an empty pane).
        let item_c = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "test.txt", cx)])
        });
        pane_c.update_in(cx, |pane, window, cx| {
            pane.add_item(Box::new(item_c.clone()), true, true, None, window, cx);
        });

        // close_pinned: true should close the pinned copy too
        workspace.update_in(cx, |workspace, window, cx| {
            let panes_count = workspace.panes().len();
            assert_eq!(panes_count, 2, "Workspace should have two panes (B and C)");

            workspace.close_item_in_all_panes(
                &CloseItemInAllPanes {
                    save_intent: Some(SaveIntent::Close),
                    close_pinned: true,
                },
                window,
                cx,
            )
        });
        cx.executor().run_until_parked();

        let item_count_b = pane_b.read_with(cx, |pane, _| pane.items_len());
        let item_count_c = pane_c.read_with(cx, |pane, _| pane.items_len());
        assert_eq!(item_count_b, 0, "Pinned item in pane B should be closed");
        assert_eq!(item_count_c, 0, "Unpinned item in pane C should be closed");
    }

    #[gpui::test]
    async fn test_close_item_in_all_panes_closes_invalid_items(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({ "file.bin": "" }))
            .await;

        let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let pane_b =
            workspace.update_in(cx, |workspace, window, cx| workspace.add_pane(window, cx));

        assert_eq!(pane_a.read_with(cx, |pane, _| pane.items_len()), 0);
        assert_eq!(pane_b.read_with(cx, |pane, _| pane.items_len()), 0);

        let invalid_item_view = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                let absolute_path = path!("/root/file.bin").as_ref();
                let (worktree, path) = project.read(cx).find_worktree(absolute_path, cx).unwrap();
                let worktree_id = worktree.read(cx).id();
                let project_path = ProjectPath { worktree_id, path };

                cx.new(|cx| {
                    InvalidItemView::new(
                        absolute_path,
                        true,
                        &anyhow::anyhow!("binary file"),
                        window,
                        cx,
                    )
                    .with_project_path(worktree, project_path)
                })
            })
        };

        let item = invalid_item_view(cx);
        pane_a.update_in(cx, |pane, window, cx| {
            pane.add_item(Box::new(item), true, true, None, window, cx)
        });

        let item = invalid_item_view(cx);
        pane_b.update_in(cx, |pane, window, cx| {
            pane.add_item(Box::new(item), true, true, None, window, cx)
        });

        assert_eq!(pane_a.read_with(cx, |pane, _| pane.items_len()), 1);
        assert_eq!(pane_b.read_with(cx, |pane, _| pane.items_len()), 1);

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.close_item_in_all_panes(&CloseItemInAllPanes::default(), window, cx)
        });
        cx.executor().run_until_parked();

        assert_eq!(pane_a.read_with(cx, |pane, _| pane.items_len()), 0);
        assert_eq!(pane_b.read_with(cx, |pane, _| pane.items_len()), 0);
    }

    #[gpui::test]
    async fn test_restoring_pinned_tabs_when_items_fail_to_deserialize(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            register_serializable_item::<TestItem>(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "test.txt": "" })).await;
        let project = Project::test(fs, ["root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        // Items whose kind has no registered descriptor always fail to deserialize,
        // which is what happens to a real item when its file or serialized state is
        // gone by the time the workspace is restored.
        let pane = restore_pane(
            &workspace,
            SerializedPane::new(
                vec![
                    SerializedItem::new("TestItem", 1, false, false),
                    SerializedItem::new("Unrestorable", 2, false, false),
                    SerializedItem::new("TestItem", 3, true, false),
                    SerializedItem::new("TestItem", 4, false, false),
                ],
                true,
                2,
            ),
            cx,
        )
        .await;
        let (items_len, pinned_count) =
            pane.read_with(cx, |pane, _| (pane.items_len(), pane.pinned_count()));
        assert_eq!(items_len, 3);
        assert_eq!(
            pinned_count, 1,
            "only the pinned item that was restored should stay pinned"
        );

        let pane = restore_pane(
            &workspace,
            SerializedPane::new(
                vec![
                    SerializedItem::new("TestItem", 1, false, false),
                    SerializedItem::new("TestItem", 2, true, false),
                    SerializedItem::new("Unrestorable", 3, false, false),
                ],
                true,
                2,
            ),
            cx,
        )
        .await;
        let (items_len, pinned_count) =
            pane.read_with(cx, |pane, _| (pane.items_len(), pane.pinned_count()));
        assert_eq!(items_len, 2);
        assert_eq!(
            pinned_count, 2,
            "an unpinned item failing to restore should not unpin anything"
        );
    }

    #[gpui::test]
    async fn test_restoring_pinned_tabs_past_max_tabs(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            register_serializable_item::<TestItem>(cx);
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.max_tabs = std::num::NonZero::new(1);
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "test.txt": "" })).await;
        let project = Project::test(fs, ["root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let (item, missing) = ("TestItem", "Unrestorable");
        for (kinds, pinned_count, expected) in [
            (vec![item; 3], 3, (3, 3)),
            // A pinned item that fails to restore must not shield the tab that shifts into its place.
            (vec![missing, item, item, item], 1, (1, 0)),
        ] {
            let children = kinds
                .iter()
                .enumerate()
                .map(|(id, kind)| SerializedItem::new(kind, id as u64, false, false))
                .collect();
            let serialized_pane = SerializedPane::new(children, true, pinned_count);
            let pane = restore_pane(&workspace, serialized_pane, cx).await;
            let restored = pane.read_with(cx, |pane, _| (pane.items_len(), pane.pinned_count()));
            assert_eq!(restored, expected);
        }
    }

    #[gpui::test]
    async fn test_restoring_active_and_preview_tabs_when_items_fail_to_deserialize(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            register_serializable_item::<TestItem>(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "test.txt": "" })).await;
        let project = Project::test(fs, ["root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        // The active and preview tabs both sit behind an item that fails to restore, so
        // their serialized indices are one ahead of where those tabs end up.
        let pane = restore_pane(
            &workspace,
            SerializedPane::new(
                vec![
                    SerializedItem::new("Unrestorable", 1, false, false),
                    SerializedItem::new("TestItem", 2, true, false),
                    SerializedItem::new("TestItem", 3, false, true),
                ],
                true,
                0,
            ),
            cx,
        )
        .await;
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.items_len(), 2);
            assert_eq!(pane.active_item_index(), 0);
            assert_eq!(
                pane.preview_item_id(),
                pane.item_for_index(1).map(|item| item.item_id()),
                "the preview tab should follow the item it was serialized with"
            );
        });

        // The active item itself fails to restore, so nothing should be activated in its
        // place and the pane should keep the tab it settled on.
        let pane = restore_pane(
            &workspace,
            SerializedPane::new(
                vec![
                    SerializedItem::new("TestItem", 1, false, false),
                    SerializedItem::new("Unrestorable", 2, true, true),
                    SerializedItem::new("TestItem", 3, false, false),
                ],
                true,
                0,
            ),
            cx,
        )
        .await;
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.items_len(), 2);
            assert_eq!(pane.active_item_index(), 1);
            assert_eq!(pane.preview_item_id(), None);
        });
    }

    #[gpui::test]
    async fn test_serializing_pinned_tabs_when_items_are_not_serializable(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            register_serializable_item::<TestItem>(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "test.txt": "" })).await;
        let project = Project::test(fs, ["root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        // A pane where the last two of four pinned tabs cannot be serialized, which is
        // what an item that failed to open turns into. Every dropped tab has to be
        // counted against the pinned region of the original pane, not against the
        // count that the earlier drops already shrank.
        let pane = serialize_pane(&workspace, &[true, true, false, false, true, true], 4, cx);
        assert_eq!(pane.children.len(), 4);
        assert_eq!(
            pane.pinned_count, 2,
            "both dropped pinned tabs should shrink the pinned count"
        );

        // The same holds when the dropped tabs lead the pinned region.
        let pane = serialize_pane(&workspace, &[false, false, true, true, true], 4, cx);
        assert_eq!(pane.children.len(), 3);
        assert_eq!(pane.pinned_count, 2);

        // Dropping an unpinned tab must leave the pinned count alone.
        let pane = serialize_pane(&workspace, &[true, true, false, true], 2, cx);
        assert_eq!(pane.children.len(), 3);
        assert_eq!(
            pane.pinned_count, 2,
            "an unpinned tab that is not serialized should not unpin anything"
        );
    }

    /// Serializes a fresh pane holding one tab per entry of `serializable`, where a
    /// `false` entry is a tab that `serialize_pane_handle` has to drop.
    fn serialize_pane(
        workspace: &Entity<Workspace>,
        serializable: &[bool],
        pinned_count: usize,
        cx: &mut VisualTestContext,
    ) -> SerializedPane {
        workspace.update_in(cx, |workspace, window, cx| {
            let pane = workspace.add_pane(window, cx);
            pane.update(cx, |pane, cx| {
                for (index, serializable) in serializable.iter().enumerate() {
                    let item: Box<dyn ItemHandle> = if *serializable {
                        Box::new(cx.new(|cx| TestItem::new(cx)))
                    } else {
                        Box::new(cx.new(|cx| {
                            InvalidItemView::new(
                                Path::new(&format!("/root/{index}.txt")),
                                true,
                                &anyhow::anyhow!("failed to open"),
                                window,
                                cx,
                            )
                        }))
                    };
                    pane.add_item(item, false, false, None, window, cx);
                }
                pane.set_pinned_count(pinned_count);
            });
            serialize_pane_handle(&pane, window, cx)
        })
    }

    async fn restore_pane(
        workspace: &Entity<Workspace>,
        serialized_pane: SerializedPane,
        cx: &mut VisualTestContext,
    ) -> Entity<Pane> {
        let (pane, task) = workspace.update_in(cx, |workspace, window, cx| {
            let pane = workspace.add_pane(window, cx);
            let weak_pane = pane.downgrade();
            let project = workspace.project().clone();
            let workspace = cx.entity().downgrade();
            let task = window.spawn(cx, async move |cx| {
                serialized_pane
                    .deserialize_to(
                        &project,
                        &weak_pane,
                        WorkspaceId::from_i64(1),
                        workspace,
                        cx,
                    )
                    .await
            });
            (pane, task)
        });
        task.await.unwrap();
        pane
    }

    mod register_project_item_tests {

        use super::*;

        // View
        struct TestPngItemView {
            focus_handle: FocusHandle,
            project_item: Entity<TestPngItem>,
            project_path: ProjectPath,
        }
        // Model
        struct TestPngItem {
            project_path: ProjectPath,
        }

        impl project::ProjectItem for TestPngItem {
            fn try_open(
                _project: &Entity<Project>,
                path: &ProjectPath,
                cx: &mut App,
            ) -> Option<Task<anyhow::Result<Entity<Self>>>> {
                if path.path.extension().unwrap() == "png" {
                    let project_path = path.clone();
                    Some(cx.spawn(async move |cx| Ok(cx.new(|_| TestPngItem { project_path }))))
                } else {
                    None
                }
            }

            fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
                None
            }

            fn project_path(&self, _: &App) -> Option<ProjectPath> {
                Some(self.project_path.clone())
            }

            fn is_dirty(&self) -> bool {
                false
            }
        }

        impl Item for TestPngItemView {
            type Event = ();
            fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
                "".into()
            }

            fn for_each_project_item(
                &self,
                cx: &App,
                callback: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
            ) {
                callback(self.project_item.entity_id(), self.project_item.read(cx));
            }

            fn buffer_kind(&self, _cx: &App) -> ItemBufferKind {
                ItemBufferKind::Singleton
            }
        }
        impl EventEmitter<()> for TestPngItemView {}
        impl Focusable for TestPngItemView {
            fn focus_handle(&self, _cx: &App) -> FocusHandle {
                self.focus_handle.clone()
            }
        }

        impl Render for TestPngItemView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                Empty
            }
        }

        impl ProjectItem for TestPngItemView {
            type Item = TestPngItem;

            fn for_project_item(
                _project: Entity<Project>,
                _pane: Option<&Pane>,
                item: Entity<Self::Item>,
                _: &mut Window,
                cx: &mut Context<Self>,
            ) -> Self
            where
                Self: Sized,
            {
                Self {
                    focus_handle: cx.focus_handle(),
                    project_item: item.clone(),
                    project_path: item.read(cx).project_path.clone(),
                }
            }
        }

        // View
        struct TestIpynbItemView {
            focus_handle: FocusHandle,
        }
        // Model
        struct TestIpynbItem {}

        impl project::ProjectItem for TestIpynbItem {
            fn try_open(
                _project: &Entity<Project>,
                path: &ProjectPath,
                cx: &mut App,
            ) -> Option<Task<anyhow::Result<Entity<Self>>>> {
                if path.path.extension().unwrap() == "ipynb" {
                    Some(cx.spawn(async move |cx| Ok(cx.new(|_| TestIpynbItem {}))))
                } else {
                    None
                }
            }

            fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
                None
            }

            fn project_path(&self, _: &App) -> Option<ProjectPath> {
                None
            }

            fn is_dirty(&self) -> bool {
                false
            }
        }

        impl Item for TestIpynbItemView {
            type Event = ();
            fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
                "".into()
            }
        }
        impl EventEmitter<()> for TestIpynbItemView {}
        impl Focusable for TestIpynbItemView {
            fn focus_handle(&self, _cx: &App) -> FocusHandle {
                self.focus_handle.clone()
            }
        }

        impl Render for TestIpynbItemView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                Empty
            }
        }

        impl ProjectItem for TestIpynbItemView {
            type Item = TestIpynbItem;

            fn for_project_item(
                _project: Entity<Project>,
                _pane: Option<&Pane>,
                _item: Entity<Self::Item>,
                _: &mut Window,
                cx: &mut Context<Self>,
            ) -> Self
            where
                Self: Sized,
            {
                Self {
                    focus_handle: cx.focus_handle(),
                }
            }
        }

        struct TestAlternatePngItemView {
            focus_handle: FocusHandle,
        }

        impl Item for TestAlternatePngItemView {
            type Event = ();
            fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
                "".into()
            }
        }

        impl EventEmitter<()> for TestAlternatePngItemView {}
        impl Focusable for TestAlternatePngItemView {
            fn focus_handle(&self, _cx: &App) -> FocusHandle {
                self.focus_handle.clone()
            }
        }

        impl Render for TestAlternatePngItemView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                Empty
            }
        }

        impl ProjectItem for TestAlternatePngItemView {
            type Item = TestPngItem;

            fn for_project_item(
                _project: Entity<Project>,
                _pane: Option<&Pane>,
                _item: Entity<Self::Item>,
                _: &mut Window,
                cx: &mut Context<Self>,
            ) -> Self
            where
                Self: Sized,
            {
                Self {
                    focus_handle: cx.focus_handle(),
                }
            }
        }

        #[gpui::test]
        async fn test_register_project_item(cx: &mut TestAppContext) {
            init_test(cx);

            cx.update(|cx| {
                register_project_item::<TestPngItemView>(cx);
                register_project_item::<TestIpynbItemView>(cx);
            });

            let fs = FakeFs::new(cx.executor());
            fs.insert_tree(
                "/root1",
                json!({
                    "one.png": "BINARYDATAHERE",
                    "two.ipynb": "{ totally a notebook }",
                    "three.txt": "editing text, sure why not?"
                }),
            )
            .await;

            let project = Project::test(fs, ["root1".as_ref()], cx).await;
            let (workspace, cx) =
                cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

            let worktree_id = project.update(cx, |project, cx| {
                project.worktrees(cx).next().unwrap().read(cx).id()
            });

            let handle = workspace
                .update_in(cx, |workspace, window, cx| {
                    let project_path = (worktree_id, rel_path("one.png"));
                    workspace.open_path(project_path, None, true, window, cx)
                })
                .await
                .unwrap();

            // Now we can check if the handle we got back errored or not
            assert_eq!(
                handle.to_any_view().entity_type(),
                TypeId::of::<TestPngItemView>()
            );

            let handle = workspace
                .update_in(cx, |workspace, window, cx| {
                    let project_path = (worktree_id, rel_path("two.ipynb"));
                    workspace.open_path(project_path, None, true, window, cx)
                })
                .await
                .unwrap();

            assert_eq!(
                handle.to_any_view().entity_type(),
                TypeId::of::<TestIpynbItemView>()
            );

            let handle = workspace
                .update_in(cx, |workspace, window, cx| {
                    let project_path = (worktree_id, rel_path("three.txt"));
                    workspace.open_path(project_path, None, true, window, cx)
                })
                .await;
            assert!(handle.is_err());
        }

        #[gpui::test]
        async fn test_reveal_if_open(cx: &mut TestAppContext) {
            init_test(cx);
            cx.update(register_project_item::<TestPngItemView>);

            let fs = FakeFs::new(cx.executor());
            fs.insert_tree(
                "/root",
                json!({
                    "one.png": "",
                    "two.png": "",
                }),
            )
            .await;
            let project = Project::test(fs, ["root".as_ref()], cx).await;
            let (workspace, cx) =
                cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
            let worktree_id = project.update(cx, |project, cx| {
                project.worktrees(cx).next().unwrap().read(cx).id()
            });
            let left_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

            let one_in_left_pane = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_path(
                        (worktree_id, rel_path("one.png")),
                        Some(left_pane.downgrade()),
                        true,
                        window,
                        cx,
                    )
                })
                .await
                .unwrap();
            let two_in_left_pane = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_path(
                        (worktree_id, rel_path("two.png")),
                        Some(left_pane.downgrade()),
                        true,
                        window,
                        cx,
                    )
                })
                .await
                .unwrap();

            let right_pane = workspace.update_in(cx, |workspace, window, cx| {
                let right_pane =
                    workspace.split_pane(left_pane.clone(), SplitDirection::Right, window, cx);
                workspace.set_active_pane(&right_pane, window, cx);
                right_pane
            });

            workspace.read_with(cx, |_, cx| {
                assert!(!WorkspaceSettings::get_global(cx).reveal_if_open);
            });
            let one_in_right_pane = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_path(
                        (worktree_id, rel_path("one.png")),
                        Some(right_pane.downgrade()),
                        true,
                        window,
                        cx,
                    )
                })
                .await
                .unwrap();
            assert_ne!(one_in_left_pane.item_id(), one_in_right_pane.item_id());

            cx.update_global(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.reveal_if_open = Some(true);
                });
            });

            let revealed_two = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_path((worktree_id, rel_path("two.png")), None, true, window, cx)
                })
                .await
                .unwrap();

            assert_eq!(revealed_two.item_id(), two_in_left_pane.item_id());
            assert_eq!(left_pane.read_with(cx, |pane, _| pane.items_len()), 2);
            assert_eq!(right_pane.read_with(cx, |pane, _| pane.items_len()), 1);
            workspace.read_with(cx, |workspace, _| {
                assert_eq!(workspace.active_pane(), &left_pane);
            });

            let two_in_right_pane = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_path(
                        (worktree_id, rel_path("two.png")),
                        Some(right_pane.downgrade()),
                        true,
                        window,
                        cx,
                    )
                })
                .await
                .unwrap();

            assert_ne!(two_in_right_pane.item_id(), two_in_left_pane.item_id());
            assert_eq!(right_pane.read_with(cx, |pane, _| pane.items_len()), 2);

            let two_in_split_pane = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.split_path((worktree_id, rel_path("two.png")), window, cx)
                })
                .await
                .unwrap();

            assert_ne!(two_in_split_pane.item_id(), two_in_left_pane.item_id());
            assert_ne!(two_in_split_pane.item_id(), two_in_right_pane.item_id());
            workspace.read_with(cx, |workspace, _| {
                assert_eq!(workspace.panes.len(), 3);
            });
        }

        #[gpui::test]
        async fn test_open_url_or_file_resolves_remote_base_path(cx: &mut TestAppContext) {
            init_test(cx);
            cx.update(register_project_item::<TestPngItemView>);

            let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
            let worktree = project.update(cx, |project, cx| {
                let worktree = project.add_test_remote_worktree("/remote/project", cx);
                project.mark_as_collab_for_testing();
                worktree
            });
            let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
            let (workspace, cx) =
                cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

            workspace.update_in(cx, |workspace, window, cx| {
                workspace.open_url_or_file(
                    "./sibling.png",
                    Some(Path::new("/remote/project/docs")),
                    window,
                    cx,
                );
            });
            cx.run_until_parked();

            let opened_item = workspace
                .read_with(cx, |workspace, cx| {
                    workspace
                        .active_item(cx)
                        .and_then(|item| item.downcast::<TestPngItemView>())
                })
                .expect("resolved remote project item should be opened");
            let project_path = opened_item.read_with(cx, |item, _| item.project_path.clone());
            assert_eq!(project_path.worktree_id, worktree_id);
            assert_eq!(project_path.path.as_ref(), rel_path("docs/sibling.png"));
        }

        #[gpui::test]
        async fn test_register_project_item_two_enter_one_leaves(cx: &mut TestAppContext) {
            init_test(cx);

            cx.update(|cx| {
                register_project_item::<TestPngItemView>(cx);
                register_project_item::<TestAlternatePngItemView>(cx);
            });

            let fs = FakeFs::new(cx.executor());
            fs.insert_tree(
                "/root1",
                json!({
                    "one.png": "BINARYDATAHERE",
                    "two.ipynb": "{ totally a notebook }",
                    "three.txt": "editing text, sure why not?"
                }),
            )
            .await;
            let project = Project::test(fs, ["root1".as_ref()], cx).await;
            let (workspace, cx) =
                cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
            let worktree_id = project.update(cx, |project, cx| {
                project.worktrees(cx).next().unwrap().read(cx).id()
            });

            let handle = workspace
                .update_in(cx, |workspace, window, cx| {
                    let project_path = (worktree_id, rel_path("one.png"));
                    workspace.open_path(project_path, None, true, window, cx)
                })
                .await
                .unwrap();

            // This _must_ be the second item registered
            assert_eq!(
                handle.to_any_view().entity_type(),
                TypeId::of::<TestAlternatePngItemView>()
            );

            let handle = workspace
                .update_in(cx, |workspace, window, cx| {
                    let project_path = (worktree_id, rel_path("three.txt"));
                    workspace.open_path(project_path, None, true, window, cx)
                })
                .await;
            assert!(handle.is_err());
        }
    }

    #[gpui::test]
    async fn test_status_bar_visibility(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, _cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        // Test with status bar shown (default)
        workspace.read_with(cx, |workspace, cx| {
            let visible = workspace.status_bar_visible(cx);
            assert!(visible, "Status bar should be visible by default");
        });

        // Test with status bar hidden
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.status_bar.get_or_insert_default().show = Some(false);
            });
        });

        workspace.read_with(cx, |workspace, cx| {
            let visible = workspace.status_bar_visible(cx);
            assert!(!visible, "Status bar should be hidden when show is false");
        });

        // Test with status bar shown explicitly
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.status_bar.get_or_insert_default().show = Some(true);
            });
        });

        workspace.read_with(cx, |workspace, cx| {
            let visible = workspace.status_bar_visible(cx);
            assert!(visible, "Status bar should be visible when show is true");
        });
    }

    #[gpui::test]
    async fn test_pane_close_active_item(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);

            workspace
                .right_dock()
                .update(cx, |right_dock, cx| right_dock.set_open(true, window, cx));

            panel
        });

        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let item_a = cx.new(TestItem::new);
        let item_b = cx.new(TestItem::new);
        let item_a_id = item_a.entity_id();
        let item_b_id = item_b.entity_id();

        pane.update_in(cx, |pane, window, cx| {
            pane.add_item(Box::new(item_a.clone()), true, true, None, window, cx);
            pane.add_item(Box::new(item_b.clone()), true, true, None, window, cx);
        });

        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.items_len(), 2);
            assert_eq!(pane.active_item().unwrap().item_id(), item_b_id);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        workspace.update_in(cx, |_, window, cx| {
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        // Assert that the `pane::CloseActiveItem` action is handled at the
        // workspace level when one of the dock panels is focused and, in that
        // case, the center pane's active item is closed but the focus is not
        // moved.
        cx.dispatch_action(pane::CloseActiveItem::default());
        cx.run_until_parked();

        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.items_len(), 1);
            assert_eq!(pane.active_item().unwrap().item_id(), item_a_id);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });
    }

    #[gpui::test]
    async fn test_pane_close_active_item_from_dock_with_all_tabs_pinned(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);

            workspace
                .right_dock()
                .update(cx, |right_dock, cx| right_dock.set_open(true, window, cx));

            panel
        });

        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let item_a = cx.new(TestItem::new);
        let item_b = cx.new(TestItem::new);
        let item_b_id = item_b.entity_id();

        pane.update_in(cx, |pane, window, cx| {
            pane.add_item(Box::new(item_a.clone()), true, true, None, window, cx);
            pane.add_item(Box::new(item_b.clone()), true, true, None, window, cx);
            pane.set_pinned_count(2);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        workspace.update_in(cx, |_, window, cx| {
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        // Every center tab is pinned, so with `close_pinned` unset this must be
        // a no-op. Dispatching it from the focused dock used to panic by
        // re-entering the workspace while it was still mid-update.
        cx.dispatch_action(pane::CloseActiveItem::default());
        cx.run_until_parked();

        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.items_len(), 2);
            assert_eq!(pane.active_item().unwrap().item_id(), item_b_id);
        });
    }

    #[gpui::test]
    async fn test_panel_zoom_preserved_across_workspace_switch(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project_a = Project::test(fs.clone(), [], cx).await;
        let project_b = Project::test(fs, [], cx).await;

        let multi_workspace_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
        cx.run_until_parked();

        multi_workspace_handle
            .update(cx, |mw, _window, cx| {
                mw.open_sidebar(cx);
            })
            .unwrap();

        let workspace_a = multi_workspace_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let _workspace_b = multi_workspace_handle
            .update(cx, |mw, window, cx| {
                mw.test_add_workspace(project_b, window, cx)
            })
            .unwrap();

        // Switch to workspace A
        multi_workspace_handle
            .update(cx, |mw, window, cx| {
                let workspace = mw.workspaces().next().unwrap().clone();
                mw.activate(workspace, None, window, cx);
            })
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace_handle.into(), cx);

        // Add a panel to workspace A's right dock and open the dock
        let panel = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace
                .right_dock()
                .update(cx, |dock, cx| dock.set_open(true, window, cx));
            panel
        });

        // Focus the panel through the workspace (matching existing test pattern)
        workspace_a.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        // Zoom the panel
        panel.update_in(cx, |panel, window, cx| {
            panel.set_zoomed(true, window, cx);
        });

        // Verify the panel is zoomed and the dock is open
        workspace_a.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.right_dock().read(cx).is_open(),
                "dock should be open before switch"
            );
            assert!(
                panel.is_zoomed(window, cx),
                "panel should be zoomed before switch"
            );
            assert!(
                panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "panel should be focused before switch"
            );
        });

        // Switch to workspace B
        multi_workspace_handle
            .update(cx, |mw, window, cx| {
                let workspace = mw.workspaces().nth(1).unwrap().clone();
                mw.activate(workspace, None, window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        // Switch back to workspace A
        multi_workspace_handle
            .update(cx, |mw, window, cx| {
                let workspace = mw.workspaces().next().unwrap().clone();
                mw.activate(workspace, None, window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        // Verify the panel is still zoomed and the dock is still open
        workspace_a.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.right_dock().read(cx).is_open(),
                "dock should still be open after switching back"
            );
            assert!(
                panel.is_zoomed(window, cx),
                "panel should still be zoomed after switching back"
            );
        });
    }

    #[gpui::test]
    async fn test_window_title_follows_active_workspace(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root1"), json!({ "a.txt": "" }))
            .await;
        fs.insert_tree(path!("/root2"), json!({ "b.txt": "" }))
            .await;

        let project_a = Project::test(fs.clone(), [path!("/root1").as_ref()], cx).await;
        let project_b = Project::test(fs, [path!("/root2").as_ref()], cx).await;

        let multi_workspace_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
        let workspace_a = multi_workspace_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace_handle.into(), cx);
        cx.run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root1"));

        // Activating a second workspace must update the shared window's title.
        multi_workspace_handle
            .update(cx, |mw, window, cx| {
                mw.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root2"));

        // Switching back must update the title again, even though workspace A's
        // own computed title hasn't changed since it was last active. This is
        // the regression: the per-workspace title cache was stale relative to
        // the shared window title.
        multi_workspace_handle
            .update(cx, |mw, window, cx| {
                mw.activate(workspace_a.clone(), None, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root1"));
    }

    #[gpui::test]
    async fn test_background_workspace_does_not_clobber_window_title(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root1"), json!({ "a.txt": "" }))
            .await;
        fs.insert_tree(path!("/root2"), json!({ "b.txt": "" }))
            .await;
        fs.insert_tree(path!("/root3"), json!({ "c.txt": "" }))
            .await;

        let project_a = Project::test(fs.clone(), [path!("/root1").as_ref()], cx).await;
        let project_b = Project::test(fs.clone(), [path!("/root2").as_ref()], cx).await;

        let multi_workspace_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));

        let cx = &mut VisualTestContext::from_window(multi_workspace_handle.into(), cx);
        cx.run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root1"));

        // Switch to workspace B; workspace A becomes a background workspace whose
        // event subscriptions are still live.
        multi_workspace_handle
            .update(cx, |mw, window, cx| {
                mw.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root2"));

        // A title-affecting change in the background workspace A must not touch
        // the shared window's title, which belongs to the active workspace B.
        project_a
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/root3"), true, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.window_title().as_deref(), Some("root2"));
    }

    fn pane_items_paths(pane: &Entity<Pane>, cx: &App) -> Vec<String> {
        pane.read(cx)
            .items()
            .flat_map(|item| {
                item.project_paths(cx)
                    .into_iter()
                    .map(|path| path.path.display(PathStyle::local()).into_owned())
            })
            .collect()
    }

    pub fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
    }

    #[gpui::test]
    async fn test_toggle_theme_mode_persists_and_updates_active_theme(cx: &mut TestAppContext) {
        use settings::{ThemeName, ThemeSelection};
        use theme::SystemAppearance;
        use zed_actions::theme::ToggleMode;

        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let settings_fs: Arc<dyn fs::Fs> = fs.clone();

        fs.insert_tree(path!("/root"), json!({ "file.rs": "fn main() {}\n" }))
            .await;

        // Build a test project and workspace view so the test can invoke
        // the workspace action handler the same way the UI would.
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        // Seed the settings file with a plain static light theme so the
        // first toggle always starts from a known persisted state.
        workspace.update_in(cx, |_workspace, _window, cx| {
            *SystemAppearance::global_mut(cx) = SystemAppearance(theme::Appearance::Light);
            settings::update_settings_file(settings_fs.clone(), cx, |settings, _cx| {
                settings.theme.theme =
                    Some(ThemeSelection::Static(ThemeName("Polar Light".into())));
            });
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();

        // Confirm the initial persisted settings contain the static theme
        // we just wrote before any toggling happens.
        let settings_text = SettingsStore::load_settings(&settings_fs).await.unwrap();
        assert!(settings_text.contains(r#""theme": "Polar Light""#));

        // Toggle once. This should migrate the persisted theme settings
        // into light/dark slots and enable system mode.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_theme_mode(&ToggleMode, window, cx);
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();

        // 1. Static -> Dynamic
        // this assertion checks theme changed from static to dynamic.
        let settings_text = SettingsStore::load_settings(&settings_fs).await.unwrap();
        let parsed: serde_json::Value = settings::parse_json_with_comments(&settings_text).unwrap();
        assert_eq!(
            parsed["theme"],
            serde_json::json!({
                "mode": "system",
                "light": "Polar Light",
                "dark": "Polar Dark"
            })
        );

        // 2. Toggle again, suppose it will change the mode to light
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_theme_mode(&ToggleMode, window, cx);
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();

        let settings_text = SettingsStore::load_settings(&settings_fs).await.unwrap();
        assert!(settings_text.contains(r#""mode": "light""#));
    }

    fn dirty_project_item(id: u64, path: &str, cx: &mut App) -> Entity<TestProjectItem> {
        let item = TestProjectItem::new(id, path, cx);
        item.update(cx, |item, _| {
            item.is_dirty = true;
        });
        item
    }

    fn new_test_project_item(
        id: u64,
        path: &str,
        worktree_id: WorktreeId,
        cx: &mut App,
    ) -> Entity<TestProjectItem> {
        let item = TestProjectItem::new(id, path, cx);
        item.update(cx, |item, _| {
            if let Some(ref mut project_path) = item.project_path {
                project_path.worktree_id = worktree_id;
            }
        });
        item
    }

    #[gpui::test]
    async fn test_zoomed_panel_without_pane_preserved_on_center_focus(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace
                .right_dock()
                .update(cx, |dock, cx| dock.set_open(true, window, cx));
            panel
        });

        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        pane.update_in(cx, |pane, window, cx| {
            let item = cx.new(TestItem::new);
            pane.add_item(Box::new(item), true, true, None, window, cx);
        });

        // Transfer focus to the panel, then zoom it. Using toggle_panel_focus
        // mirrors the real-world flow and avoids side effects from directly
        // focusing the panel while the center pane is active.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.set_zoomed(true, window, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.right_dock().read(cx).is_open());
            assert!(panel.is_zoomed(window, cx));
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        // Simulate a spurious pane::Event::Focus on the center pane while the
        // panel still has focus. This mirrors what happens during macOS window
        // activation: the center pane fires a focus event even though actual
        // focus remains on the dock panel.
        pane.update_in(cx, |_, _, cx| {
            cx.emit(pane::Event::Focus);
        });

        // The dock must remain open because the panel had focus at the time the
        // event was processed. Before the fix, dock_to_preserve was None for
        // panels that don't implement pane(), causing the dock to close.
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.right_dock().read(cx).is_open(),
                "Dock should stay open when its zoomed panel (without pane()) still has focus"
            );
            assert!(panel.is_zoomed(window, cx));
        });
    }

    #[gpui::test]
    async fn test_panels_stay_open_after_position_change_and_settings_update(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        // Add two panels to the left dock and open it.
        let (panel_a, panel_b) = workspace.update_in(cx, |workspace, window, cx| {
            let panel_a = cx.new(|cx| TestPanel::new(DockPosition::Left, 100, cx));
            let panel_b = cx.new(|cx| TestPanel::new(DockPosition::Left, 101, cx));
            workspace.add_panel(panel_a.clone(), window, cx);
            workspace.add_panel(panel_b.clone(), window, cx);
            workspace.left_dock().update(cx, |dock, cx| {
                dock.set_open(true, window, cx);
                dock.activate_panel(0, window, cx);
            });
            (panel_a, panel_b)
        });

        workspace.update_in(cx, |workspace, _, cx| {
            assert!(workspace.left_dock().read(cx).is_open());
        });

        // Simulate a feature flag changing default dock positions: both panels
        // move from Left to Right.
        workspace.update_in(cx, |_workspace, _window, cx| {
            panel_a.update(cx, |p, _cx| p.position = DockPosition::Right);
            panel_b.update(cx, |p, _cx| p.position = DockPosition::Right);
            cx.update_global::<SettingsStore, _>(|_, _| {});
        });

        // Both panels should now be in the right dock.
        workspace.update_in(cx, |workspace, _, cx| {
            let right_dock = workspace.right_dock().read(cx);
            assert_eq!(right_dock.panels_len(), 2);
        });

        // Open the right dock and activate panel_b (simulating the user
        // opening the panel after it moved).
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.right_dock().update(cx, |dock, cx| {
                dock.set_open(true, window, cx);
                dock.activate_panel(1, window, cx);
            });
        });

        // Now trigger another SettingsStore change
        workspace.update_in(cx, |_workspace, _window, cx| {
            cx.update_global::<SettingsStore, _>(|_, _| {});
        });

        workspace.update_in(cx, |workspace, _, cx| {
            assert!(
                workspace.right_dock().read(cx).is_open(),
                "Right dock should still be open after a settings change"
            );
            assert_eq!(
                workspace.right_dock().read(cx).panels_len(),
                2,
                "Both panels should still be in the right dock"
            );
        });
    }

    #[gpui::test]
    async fn test_most_recent_active_path_skips_read_only_paths(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "src": { "main.py": "" },
                ".venv": { "lib": { "dep.py": "" } },
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let worktree_id = project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        // Configure .venv as read-only
        workspace.update_in(cx, |_workspace, _window, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(r#"{"read_only_files": ["**/.venv/**"]}"#, cx)
                    .ok();
            });
        });

        let item_dep = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new_in_worktree(
                1001,
                ".venv/lib/dep.py",
                worktree_id,
                cx,
            )])
        });

        // dep.py is active but matches read_only_files → should be skipped
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item_dep.clone()), None, true, window, cx);
        });
        let path = workspace.read_with(cx, |workspace, cx| workspace.most_recent_active_path(cx));
        assert_eq!(path, None);
    }

    #[gpui::test]
    async fn test_recent_navigation_history_tracks_removed_entries(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "dir": { "deleted.rs": "", "excluded.rs": "" },
                "dir2": { "retained.rs": "" },
                "replaced.rs": "old",
            }),
        )
        .await;
        fs.insert_tree(path!("/other"), json!({ "dir": { "deleted.rs": "" } }))
            .await;
        let project = Project::test(
            fs.clone(),
            [path!("/project").as_ref(), path!("/other").as_ref()],
            cx,
        )
        .await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let database = cx.update(|_, cx| WorkspaceDb::global(cx));
        let workspace_id = database.next_id().await.unwrap();
        let original_history = [
            path!("/project/dir/deleted.rs"),
            path!("/project/dir/excluded.rs"),
            path!("/project/dir2/retained.rs"),
            path!("/project/replaced.rs"),
            path!("/other/dir/deleted.rs"),
        ]
        .map(PathBuf::from)
        .to_vec();
        workspace.update(cx, |workspace, _| {
            workspace.set_database_id(workspace_id);
            workspace.persisted_recent_navigation_history = original_history.clone();
        });
        let excluded_path = project.read_with(cx, |project, cx| {
            project
                .project_path_for_absolute_path(Path::new(path!("/project/dir/excluded.rs")), cx)
                .unwrap()
        });
        let _excluded_buffer = project
            .update(cx, |project, cx| project.open_buffer(excluded_path, cx))
            .await
            .unwrap();
        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.file_scan_exclusions =
                        Some(SplicingVec::from(vec!["**/excluded.rs".to_owned()]));
                });
            });
        });
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            let path = project
                .project_path_for_absolute_path(Path::new(path!("/project/dir/excluded.rs")), cx)
                .unwrap();
            assert!(project.entry_for_path(&path, cx).is_none());
        });
        assert_eq!(
            workspace.read_with(cx, |workspace, _| workspace
                .persisted_recent_navigation_history
                .clone()),
            original_history
        );

        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace
                    .recent_navigation_history_iter(cx)
                    .map(|(_, path)| path.unwrap())
                    .collect::<Vec<_>>(),
                original_history
            );
        });

        fs.pause_events();
        fs.remove_file(
            Path::new(path!("/project/replaced.rs")),
            RemoveOptions::default(),
        )
        .await
        .unwrap();
        fs.insert_file(path!("/project/replaced.rs"), b"new".to_vec())
            .await;
        fs.unpause_events_and_flush();
        cx.run_until_parked();
        assert_eq!(
            workspace.read_with(cx, |workspace, _| workspace
                .persisted_recent_navigation_history
                .clone()),
            original_history
        );

        let (worktree_id, directory_entry_id) = project.read_with(cx, |project, cx| {
            let path = project
                .project_path_for_absolute_path(Path::new(path!("/project/dir")), cx)
                .unwrap();
            (
                path.worktree_id,
                project.entry_for_path(&path, cx).unwrap().id,
            )
        });
        fs.remove_dir(
            Path::new(path!("/project/dir")),
            RemoveOptions {
                recursive: true,
                ..RemoveOptions::default()
            },
        )
        .await
        .unwrap();
        cx.run_until_parked();
        let expected = [
            path!("/project/dir2/retained.rs"),
            path!("/project/replaced.rs"),
            path!("/other/dir/deleted.rs"),
        ]
        .map(PathBuf::from)
        .to_vec();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.persisted_recent_navigation_history, expected);
            assert_eq!(
                workspace
                    .recent_navigation_history_iter(cx)
                    .map(|(_, path)| path.unwrap())
                    .collect::<Vec<_>>(),
                expected
            );
        });
        let metadata_calls = fs.metadata_call_count();
        workspace.update(cx, |workspace, cx| {
            workspace.persisted_recent_navigation_history = original_history;
            workspace.remove_deleted_navigation_history(
                worktree_id,
                &vec![(
                    rel_path("dir").into(),
                    directory_entry_id,
                    PathChange::Removed,
                )]
                .into(),
                cx,
            );
            assert_eq!(workspace.persisted_recent_navigation_history, expected);
        });
        cx.run_until_parked();
        assert_eq!(fs.metadata_call_count(), metadata_calls);
        cx.executor().advance_clock(SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
        assert_eq!(
            database
                .workspace_for_id(workspace_id)
                .unwrap()
                .recent_navigation_history,
            expected
        );
    }

    #[gpui::test]
    async fn test_recent_navigation_history_preserves_live_deleted_buffers(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ "a.rs": "a", "b.rs": "b", "c.rs": "c" }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let path_a = project.read_with(cx, |project, cx| {
            project
                .project_path_for_absolute_path(Path::new(path!("/project/a.rs")), cx)
                .unwrap()
        });
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(path_a.clone(), cx))
            .await
            .unwrap();
        let (entry_id_a, entry_id_b) = project.read_with(cx, |project, cx| {
            let path_b = ProjectPath {
                worktree_id: path_a.worktree_id,
                path: rel_path("b.rs").into(),
            };
            (
                project.entry_for_path(&path_a, cx).unwrap().id.to_proto(),
                project.entry_for_path(&path_b, cx).unwrap().id.to_proto(),
            )
        });
        let item_a = cx.new(|cx| {
            TestItem::new(cx).with_dirty(true).with_project_items(&[
                TestProjectItem::new_in_worktree(entry_id_a, "a.rs", path_a.worktree_id, cx),
            ])
        });
        let item_b = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new_in_worktree(
                entry_id_b,
                "b.rs",
                path_a.worktree_id,
                cx,
            )])
        });
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item_a.clone()), None, true, window, cx);
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item_b.clone()), None, true, window, cx);
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&item_a, false, false, window, cx);
        });
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(
                workspace.persisted_recent_navigation_history,
                vec![
                    PathBuf::from(path!("/project/a.rs")),
                    PathBuf::from(path!("/project/b.rs"))
                ]
            );
        });
        fs.remove_file(Path::new(path!("/project/a.rs")), RemoveOptions::default())
            .await
            .unwrap();
        cx.run_until_parked();
        let expected = vec![PathBuf::from(path!("/project/b.rs"))];
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.persisted_recent_navigation_history, expected);
            assert_eq!(workspace.last_active_project_path, None);
            assert_eq!(
                workspace
                    .recent_navigation_history_iter(cx)
                    .map(|(_, path)| path.unwrap())
                    .collect::<Vec<_>>(),
                expected
            );
        });
        pane.read_with(cx, |pane, cx| {
            assert_eq!(pane.items_len(), 2);
            let mut paths = Vec::new();
            pane.nav_history()
                .for_each_entry(cx, &mut |entry, (path, _)| {
                    if entry.item.id() == item_a.entity_id() {
                        paths.push(path);
                    }
                });
            assert_eq!(paths, vec![path_a.clone()]);
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&item_b, false, false, window, cx);
        });
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.go_back(pane.downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| workspace
                .active_item(cx)
                .unwrap()
                .item_id()),
            item_a.entity_id()
        );
        project
            .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
            .await
            .unwrap();
        item_a.update(cx, |_, cx| cx.emit(ItemEvent::UpdateBreadcrumbs));
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(
                workspace.persisted_recent_navigation_history,
                vec![
                    PathBuf::from(path!("/project/a.rs")),
                    PathBuf::from(path!("/project/b.rs"))
                ]
            );
        });

        let path_c = ProjectPath {
            worktree_id: path_a.worktree_id,
            path: rel_path("c.rs").into(),
        };
        let buffer_c = project
            .update(cx, |project, cx| project.open_buffer(path_c.clone(), cx))
            .await
            .unwrap();
        let entry_id_c = project.read_with(cx, |project, cx| {
            project.entry_for_path(&path_c, cx).unwrap().id.to_proto()
        });
        let item_c = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new_in_worktree(
                entry_id_c,
                "c.rs",
                path_a.worktree_id,
                cx,
            )])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item_c.clone()), None, true, window, cx);
        });
        for path in [path!("/project/a.rs"), path!("/project/c.rs")] {
            fs.remove_file(Path::new(path), RemoveOptions::default())
                .await
                .unwrap();
        }
        cx.run_until_parked();
        pane.update_in(cx, |pane, window, cx| {
            pane.remove_item(item_a.entity_id(), false, false, window, cx);
            pane.remove_item(item_c.entity_id(), false, false, window, cx);
        });
        drop(buffer);
        drop(buffer_c);
        drop(item_a);
        drop(item_c);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.persisted_recent_navigation_history, expected);
            assert_eq!(
                workspace
                    .recent_navigation_history_iter(cx)
                    .map(|(_, path)| path.unwrap())
                    .collect::<Vec<_>>(),
                expected
            );
        });
    }

    #[gpui::test]
    async fn test_recent_navigation_history_includes_persisted_paths(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "a.rs": "",
                "b.rs": "",
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let worktree_id = project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        let item_a = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new_in_worktree(
                1,
                "a.rs",
                worktree_id,
                cx,
            )])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item_a), None, true, window, cx);
        });

        assert_eq!(
            workspace.read_with(cx, |workspace, _| {
                workspace.persisted_recent_navigation_history.clone()
            }),
            vec![PathBuf::from(path!("/project/a.rs"))]
        );

        workspace.update(cx, |workspace, _| {
            workspace.persisted_recent_navigation_history = vec![
                PathBuf::from(path!("/project/b.rs")),
                PathBuf::from(path!("/project/a.rs")),
                PathBuf::from(path!("/outside/z.rs")),
            ];
        });

        let history = workspace.read_with(cx, |workspace, cx| {
            workspace
                .recent_navigation_history_iter(cx)
                .map(|(project_path, _)| {
                    <RelPath as AsRef<Path>>::as_ref(&project_path.path).to_path_buf()
                })
                .collect::<Vec<_>>()
        });

        assert_eq!(history, vec![PathBuf::from("a.rs"), PathBuf::from("b.rs")]);
    }

    #[gpui::test]
    async fn test_active_project_path_changes_are_persisted(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        cx.update(register_serializable_item::<TestItem>);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "a.rs": "",
                "b.rs": "",
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let worktree_id = project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let path_b = ProjectPath {
            worktree_id,
            path: rel_path("b.rs").into(),
        };

        let database = cx.update(|_, cx| WorkspaceDb::global(cx));
        let workspace_id = database.next_id().await.unwrap();
        workspace.update(cx, |workspace, _| workspace.set_database_id(workspace_id));

        let project_item =
            cx.update(|_, cx| TestProjectItem::new_in_worktree(1, "a.rs", worktree_id, cx));
        let item =
            cx.new(|cx| TestItem::new(cx).with_project_items(std::slice::from_ref(&project_item)));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });

        cx.executor().advance_clock(SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
        assert_eq!(
            database
                .workspace_for_id(workspace_id)
                .unwrap()
                .recent_navigation_history,
            vec![PathBuf::from(path!("/project/a.rs"))]
        );
        assert!(workspace.read_with(cx, |workspace, _| {
            workspace.last_active_project_path.is_some()
        }));

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.clear_navigation_history(window, cx);
            assert!(workspace.persisted_recent_navigation_history.is_empty());
            assert!(workspace.last_active_project_path.is_none());
        });
        item.update(cx, |_, cx| {
            cx.emit(ItemEvent::UpdateBreadcrumbs);
        });
        assert_eq!(
            workspace.read_with(cx, |workspace, _| {
                workspace.persisted_recent_navigation_history.clone()
            }),
            vec![PathBuf::from(path!("/project/a.rs"))]
        );

        project_item.update(cx, |project_item, _| {
            project_item.project_path = Some(path_b.clone());
        });
        item.update(cx, |_, cx| {
            cx.emit(ItemEvent::UpdateBreadcrumbs);
        });
        assert_eq!(
            workspace.read_with(cx, |workspace, _| {
                workspace.persisted_recent_navigation_history.clone()
            }),
            vec![
                PathBuf::from(path!("/project/b.rs")),
                PathBuf::from(path!("/project/a.rs")),
            ]
        );

        cx.executor().advance_clock(SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
        let serialized_workspace = database.workspace_for_id(workspace_id).unwrap();
        assert_eq!(
            serialized_workspace.recent_navigation_history,
            vec![
                PathBuf::from(path!("/project/b.rs")),
                PathBuf::from(path!("/project/a.rs")),
            ]
        );

        assert!(workspace.read_with(cx, |workspace, _| {
            workspace._schedule_serialize_workspace.is_none()
        }));
        item.update(cx, |_, cx| {
            cx.emit(ItemEvent::UpdateBreadcrumbs);
        });
        assert!(workspace.read_with(cx, |workspace, _| {
            workspace._schedule_serialize_workspace.is_none()
        }));

        workspace.update(cx, |workspace, _| {
            workspace.persisted_recent_navigation_history.clear();
        });
        workspace
            .update_in(cx, |_, window, cx| {
                Workspace::load_workspace(serialized_workspace, Vec::new(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            workspace.read_with(cx, |workspace, _| {
                workspace.persisted_recent_navigation_history.clone()
            }),
            vec![
                PathBuf::from(path!("/project/b.rs")),
                PathBuf::from(path!("/project/a.rs")),
            ]
        );
    }

    #[gpui::test]
    async fn test_persisted_recent_navigation_history_is_bounded_mru(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({})).await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let worktree_id = project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        for index in 0..=MAX_RECENT_SELECTIONS {
            workspace.update(cx, |workspace, cx| {
                assert!(workspace.remember_navigation_history_path(
                    &ProjectPath {
                        worktree_id,
                        path: rel_path(&format!("{index}.rs")).into(),
                    },
                    cx,
                ));
            });
        }

        let expected = (1..=MAX_RECENT_SELECTIONS)
            .rev()
            .map(|index| PathBuf::from(path!("/project")).join(format!("{index}.rs")))
            .collect::<Vec<_>>();
        assert_eq!(
            workspace.read_with(cx, |workspace, _| {
                workspace.persisted_recent_navigation_history.clone()
            }),
            expected
        );

        workspace.update(cx, |workspace, cx| {
            assert!(workspace.remember_navigation_history_path(
                &ProjectPath {
                    worktree_id,
                    path: rel_path("10.rs").into(),
                },
                cx,
            ));
        });
        let history = workspace.read_with(cx, |workspace, _| {
            workspace.persisted_recent_navigation_history.clone()
        });
        assert_eq!(history.len(), MAX_RECENT_SELECTIONS);
        assert_eq!(
            history.first(),
            Some(&PathBuf::from(path!("/project/10.rs")))
        );
        assert_eq!(
            history
                .iter()
                .filter(|path| *path == path!("/project/10.rs"))
                .count(),
            1
        );
    }

    #[gpui::test]
    async fn test_project_rename_updates_persisted_navigation_history(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "dir": { "a.rs": "" },
                "other.rs": "",
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let (worktree_id, directory_entry_id) = project.update(cx, |project, cx| {
            let worktree_id = project.worktrees(cx).next().unwrap().read(cx).id();
            let directory_path = ProjectPath {
                worktree_id,
                path: rel_path("dir").into(),
            };
            let entry_id = project.entry_for_path(&directory_path, cx).unwrap().id;
            (worktree_id, entry_id)
        });

        workspace.update(cx, |workspace, _| {
            workspace.persisted_recent_navigation_history = vec![
                PathBuf::from(path!("/project/other.rs")),
                PathBuf::from(path!("/project/dir/a.rs")),
                PathBuf::from(path!("/project/renamed/a.rs")),
            ];
        });

        project
            .update(cx, |project, cx| {
                project.rename_entry(
                    directory_entry_id,
                    ProjectPath {
                        worktree_id,
                        path: rel_path("renamed").into(),
                    },
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        assert_eq!(
            workspace.read_with(cx, |workspace, _| {
                workspace.persisted_recent_navigation_history.clone()
            }),
            vec![
                PathBuf::from(path!("/project/other.rs")),
                PathBuf::from(path!("/project/renamed/a.rs")),
            ]
        );
    }

    #[gpui::test]
    async fn test_open_url_or_file_routes_urls(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                "file.txt": "content",
                "subdir": {
                    "nested.txt": "nested content"
                }
            }),
        )
        .await;

        let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        // Test opening an HTTPS URL - should go to open_url
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.open_url_or_file("https://example.com", None, window, cx);
        });
        assert_eq!(cx.opened_url(), Some("https://example.com".to_string()));

        // Test opening an HTTP URL - should go to open_url
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.open_url_or_file("http://example.com", None, window, cx);
        });
        assert_eq!(cx.opened_url(), Some("http://example.com".to_string()));

        // Test opening other URI schemes - should go to open_url
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.open_url_or_file("mailto:test@example.com", None, window, cx);
        });
        assert_eq!(cx.opened_url(), Some("mailto:test@example.com".to_string()));

        // Test opening a path that doesn't exist and doesn't match project - should fallback to open_url
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.open_url_or_file("nonexistent.txt", None, window, cx);
        });
        assert_eq!(cx.opened_url(), Some("nonexistent.txt".to_string()));
    }

    #[gpui::test]
    async fn test_serialized_dock_state_not_replayed_over_manual_panel_changes(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.bottom_dock().update(cx, |dock, cx| {
                dock.restore_serialized_state(
                    DockData {
                        visible: true,
                        active_panel: Some(SecondTestPanel::persistent_name().to_string()),
                        zoom: false,
                    },
                    window,
                    cx,
                );
            });
        });

        let first_panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        let second_panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| SecondTestPanel {
                focus_handle: cx.focus_handle(),
                zoomed: false,
                position: DockPosition::Bottom,
            });
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        workspace.read_with(cx, |workspace, cx| {
            let dock = workspace.bottom_dock().read(cx);
            assert!(dock.is_open());
            assert_eq!(
                dock.active_panel().map(|panel| panel.panel_id()),
                Some(second_panel.entity_id()),
            );
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace
                    .bottom_dock()
                    .read(cx)
                    .active_panel()
                    .map(|panel| panel.panel_id()),
                Some(first_panel.entity_id()),
            );
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 300, cx));
            workspace.add_panel(panel, window, cx);
        });
        workspace.read_with(cx, |workspace, cx| {
            let dock = workspace.bottom_dock().read(cx);
            assert!(dock.is_open());
            assert_eq!(
                dock.active_panel().map(|panel| panel.panel_id()),
                Some(first_panel.entity_id()),
            );
        });
    }

    #[gpui::test]
    async fn test_lazy_panels_come_back_unless_closed(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            register_lazy_panel::<SecondTestPanel>(
                |workspace, window, cx| {
                    if workspace.panel::<SecondTestPanel>(cx).is_none() {
                        let panel = cx.new(|cx| SecondTestPanel {
                            focus_handle: cx.focus_handle(),
                            zoomed: false,
                            position: DockPosition::Bottom,
                        });
                        workspace.add_panel(panel, window, cx);
                    }
                },
                cx,
            )
        });
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| SecondTestPanel {
                focus_handle: cx.focus_handle(),
                zoomed: false,
                position: DockPosition::Bottom,
            });
            workspace.add_panel(panel, window, cx);
            workspace.focus_panel::<SecondTestPanel>(window, cx);
        });
        let open = workspace.read_with(cx, |workspace, cx| workspace.open_lazy_panels(cx));
        assert_eq!(open.as_deref(), Some(r#"["SecondTestPanel"]"#));

        // Closing it hides its dock with it active: that is the user closing it.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.close_panel::<SecondTestPanel>(window, cx);
        });
        let closed = workspace.read_with(cx, |workspace, cx| workspace.open_lazy_panels(cx));
        assert_eq!(closed.as_deref(), Some("[]"));

        let workspace_id = WorkspaceId::from_i64(4242);
        cx.update(|_, cx| db::kvp::KeyValueStore::global(cx))
            .write_kvp(
                lazy_panels_key(workspace_id),
                r#"["SecondTestPanel"]"#.to_string(),
            )
            .await
            .expect("writes the saved panels");
        workspace.update_in(cx, |workspace, window, cx| {
            if let Some(panel) = workspace.panel::<SecondTestPanel>(cx) {
                workspace.remove_panel(&panel, window, cx);
            }
            assert!(workspace.panel::<SecondTestPanel>(cx).is_none());
            workspace.restore_lazy_panels(workspace_id, window, cx);
            assert!(workspace.panel::<SecondTestPanel>(cx).is_some());
        });
    }

    #[gpui::test]
    async fn test_closed_dock_not_reopened_by_late_serialized_panel(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.bottom_dock().update(cx, |dock, cx| {
                dock.restore_serialized_state(
                    DockData {
                        visible: true,
                        active_panel: Some(SecondTestPanel::persistent_name().to_string()),
                        zoom: false,
                    },
                    window,
                    cx,
                );
            });
        });
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.bottom_dock().read(cx).is_open());
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .bottom_dock()
                .update(cx, |dock, cx| dock.set_open(false, window, cx));
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| SecondTestPanel {
                focus_handle: cx.focus_handle(),
                zoomed: false,
                position: DockPosition::Bottom,
            });
            workspace.add_panel(panel, window, cx);
        });

        workspace.read_with(cx, |workspace, cx| {
            assert!(!workspace.bottom_dock().read(cx).is_open());
        });
    }

    #[gpui::test]
    async fn test_stale_serialized_dock_state_discarded_when_panel_loading_finishes(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.bottom_dock().update(cx, |dock, cx| {
                dock.restore_serialized_state(
                    DockData {
                        visible: true,
                        active_panel: Some(SecondTestPanel::persistent_name().to_string()),
                        zoom: false,
                    },
                    window,
                    cx,
                );
            });
        });

        workspace.update(cx, |workspace, cx| {
            workspace.finish_dock_restoration(cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| SecondTestPanel {
                focus_handle: cx.focus_handle(),
                zoomed: false,
                position: DockPosition::Bottom,
            });
            workspace.add_panel(panel, window, cx);
        });
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace
                    .bottom_dock()
                    .read(cx)
                    .active_panel()
                    .map(|panel| panel.panel_id()),
                None,
                "stale dock restoration state should not replay after panel loading finished",
            );
        });
    }

    #[gpui::test]
    async fn test_serialized_state_for_missing_panel_dropped_after_restoration_finishes(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        workspace.update(cx, |workspace, cx| {
            workspace.finish_dock_restoration(cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.bottom_dock().update(cx, |dock, cx| {
                dock.restore_serialized_state(
                    DockData {
                        visible: true,
                        active_panel: Some(SecondTestPanel::persistent_name().to_string()),
                        zoom: false,
                    },
                    window,
                    cx,
                );
            });
        });
        workspace.read_with(cx, |workspace, cx| {
            let dock = workspace.bottom_dock().read(cx);
            assert!(
                !dock.is_open(),
                "dock must not open for a panel that can no longer register",
            );
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| SecondTestPanel {
                focus_handle: cx.focus_handle(),
                zoomed: false,
                position: DockPosition::Bottom,
            });
            workspace.add_panel(panel, window, cx);
        });
        workspace.read_with(cx, |workspace, cx| {
            assert!(
                !workspace.bottom_dock().read(cx).is_open(),
                "stale dock state must not replay when the panel registers much later",
            );
        });
    }

    #[gpui::test]
    async fn test_serialized_zoom_not_applied_while_waiting_for_serialized_panel(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let first_panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
            panel
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.bottom_dock().update(cx, |dock, cx| {
                dock.restore_serialized_state(
                    DockData {
                        visible: true,
                        active_panel: Some(SecondTestPanel::persistent_name().to_string()),
                        zoom: true,
                    },
                    window,
                    cx,
                );
            });
        });
        workspace.read_with(cx, |_, cx| {
            assert!(
                !first_panel.read(cx).zoomed,
                "serialized zoom should not apply to another panel while the serialized active panel is loading",
            );
        });

        let second_panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| SecondTestPanel {
                focus_handle: cx.focus_handle(),
                zoomed: false,
                position: DockPosition::Bottom,
            });
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        workspace.read_with(cx, |workspace, cx| {
            let dock = workspace.bottom_dock().read(cx);
            assert!(dock.is_open());
            assert_eq!(
                dock.active_panel().map(|panel| panel.panel_id()),
                Some(second_panel.entity_id()),
            );
            assert!(!first_panel.read(cx).zoomed);
            assert!(second_panel.read(cx).zoomed);
        });
    }

    #[gpui::test]
    async fn test_panel_buttons_work_while_dock_is_zoomed(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        // Workspace actions are registered on the `MultiWorkspace` root, so a bare `Workspace`
        // window wouldn't route dispatched actions to the workspace.
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());

        let (zoomed_panel, sibling_panel) = workspace.update_in(cx, |workspace, window, cx| {
            workspace.register_action(|workspace, _: &ToggleSecondTestPanel, window, cx| {
                workspace.toggle_panel_focus::<SecondTestPanel>(window, cx);
            });
            // Bottom dock panels sit in the toolbox menu rather than as their own status
            // bar buttons, so the buttons under test are the right dock's.
            let sibling_panel = cx.new(|cx| SecondTestPanel {
                focus_handle: cx.focus_handle(),
                zoomed: false,
                position: DockPosition::Right,
            });
            workspace.add_panel(sibling_panel.clone(), window, cx);
            let zoomed_panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
            workspace.add_panel(zoomed_panel.clone(), window, cx);
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
            (zoomed_panel, sibling_panel)
        });
        zoomed_panel.update(cx, |_, cx| cx.emit(PanelEvent::ZoomIn));
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Right));
        });

        let sibling_button = cx
            .debug_bounds("ICON-Terminal")
            .expect("sibling panel button should be rendered in the status bar");
        cx.simulate_click(sibling_button.center(), Modifiers::none());
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            let dock = workspace.right_dock().read(cx);
            assert!(dock.is_open());
            assert_eq!(
                dock.active_panel().map(|panel| panel.panel_id()),
                Some(sibling_panel.entity_id()),
            );
            assert!(
                sibling_panel
                    .read(cx)
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            );
        });

        sibling_panel.update(cx, |_, cx| cx.emit(PanelEvent::ZoomIn));
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Right));
        });

        let close_button = cx
            .debug_bounds("ICON-Terminal")
            .expect("active panel button should be rendered in the status bar");
        cx.simulate_click(close_button.center(), Modifiers::none());
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(!workspace.right_dock().read(cx).is_open());
            assert_eq!(workspace.zoomed_position, None);
        });
    }

    actions!(test_only, [ToggleSecondTestPanel]);

    struct SecondTestPanel {
        focus_handle: FocusHandle,
        zoomed: bool,
        position: DockPosition,
    }

    impl EventEmitter<PanelEvent> for SecondTestPanel {}

    impl Focusable for SecondTestPanel {
        fn focus_handle(&self, _cx: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }

    impl Render for SecondTestPanel {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("second-test-panel")
                .track_focus(&self.focus_handle(cx))
        }
    }

    impl Panel for SecondTestPanel {
        fn persistent_name() -> &'static str {
            "SecondTestPanel"
        }

        fn panel_key() -> &'static str {
            "SecondTestPanel"
        }

        fn position(&self, _: &Window, _: &App) -> DockPosition {
            self.position
        }

        fn position_is_valid(&self, _: DockPosition) -> bool {
            true
        }

        fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}

        fn default_size(&self, _: &Window, _: &App) -> Pixels {
            px(300.)
        }

        fn icon(&self, _: &Window, _: &App) -> Option<ui::IconName> {
            Some(ui::IconName::Terminal)
        }

        fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
            Some("Second Test Panel")
        }

        fn toggle_action(&self) -> Box<dyn Action> {
            ToggleSecondTestPanel.boxed_clone()
        }

        fn activation_priority(&self) -> u32 {
            200
        }

        fn is_zoomed(&self, _: &Window, _: &App) -> bool {
            self.zoomed
        }

        fn set_zoomed(&mut self, zoomed: bool, _: &mut Window, _: &mut Context<Self>) {
            self.zoomed = zoomed;
        }
    }
}
