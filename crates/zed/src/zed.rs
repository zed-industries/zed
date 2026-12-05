mod app_menus;
pub mod edit_prediction_registry;
#[cfg(target_os = "macos")]
pub(crate) mod mac_only_instance;
mod migrate;
#[cfg(target_os = "macos")]
pub(crate) mod move_to_applications;
mod open_listener;
mod open_url_modal;
mod quick_action_bar;
pub mod remote_debug;
pub mod telemetry_log;
#[cfg(all(target_os = "macos", feature = "visual-tests"))]
pub mod visual_tests;
#[cfg(target_os = "windows")]
pub(crate) mod windows_only_instance;

use agent_settings::{UserAgentsMdState, init_user_agents_md};
use agent_ui::AgentDiffToolbar;
use anyhow::Context as _;
pub use app_menus::*;
use assets::Assets;

use breadcrumbs::Breadcrumbs;
use client::zed_urls;
use collections::VecDeque;
use debugger_ui::debugger_panel::DebugPanel;
use editor::{Editor, MultiBuffer};
use extension_host::ExtensionStore;
use feature_flags::{FeatureFlagAppExt as _, PanicFeatureFlag};
use fs::Fs;
use futures::FutureExt as _;
use futures::{StreamExt, channel::mpsc, select_biased};
use git_ui::branch_diff::BranchDiffToolbar;
use git_ui::commit_view::CommitViewToolbar;
use git_ui::git_panel::GitPanel;
use git_ui::project_diff::ProjectDiffToolbar;
use git_ui::solo_diff_view::{SoloDiffGitToolbar, SoloDiffStyleToolbar};
use git_ui::staged_diff::StagedDiffToolbar;
use git_ui::unstaged_diff::UnstagedDiffToolbar;
use git_ui_core::file_diff_view::FileDiffStyleToolbar;
use gpui::{
    Action, App, AppContext as _, AsyncWindowContext, ClipboardItem, Context, DismissEvent,
    Element, Entity, FocusHandle, Focusable, Image, ImageFormat, KeyBinding, ParentElement,
    PathPromptOptions, PromptLevel, ReadGlobal, SharedString, Size, Task, TaskExt, TitlebarOptions,
    UpdateGlobal, WeakEntity, Window, WindowBounds, WindowHandle, WindowKind, WindowOptions,
    actions, image_cache, img, point, px, retain_all,
};
use image_viewer::ImageInfo;
use language::Capability;
use language_onboarding::BasedPyrightBanner;
use language_tools::lsp_button::{self, LspButton};
use language_tools::lsp_log_view::LspLogToolbarItemView;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use migrate::{MigrationBanner, MigrationEvent, MigrationNotification, MigrationType};
use migrator::migrate_keymap;
use onboarding::multibuffer_hint::MultibufferHint;
pub use open_listener::*;
use outline_panel::OutlinePanel;
use paths::{
    local_debug_file_relative_path, local_settings_file_relative_path,
    local_tasks_file_relative_path,
};
use project::{
    DirectoryLister, DisableAiSettings, ProjectItem,
    project_settings::{SettingsObserver, SettingsObserverEvent},
};
use project_panel::ProjectPanel;
use quick_action_bar::QuickActionBar;
use recent_projects::open_remote_project;
use release_channel::{AppCommitSha, AppVersion, ReleaseChannel};
use rope::Rope;
use search::project_search::ProjectSearchBar;
use settings::{
    BaseKeymap, DEFAULT_KEYMAP_PATH, DefaultOpenBehavior, InvalidSettingsError, KeybindSource,
    KeymapFile, KeymapFileLoadResult, MigrationStatus, SPECIFIC_OVERRIDES_KEYMAP_PATH, Settings,
    SettingsFile, SettingsStore, VIM_KEYMAP_PATH, initial_local_debug_tasks_content,
    initial_project_settings_content, initial_tasks_content, update_settings_file,
};
use sidebar::Sidebar;
#[cfg(debug_assertions)]
use workspace::workspace_error::{ErrorAction, ErrorSeverity, WorkspaceError};

use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::Arc,
    sync::atomic::{self, AtomicBool},
};
use terminal_view::terminal_panel::{self, TerminalPanel};
use theme::{ActiveTheme, SystemAppearance, ThemeRegistry};
use theme_settings::{ThemeSettings, load_user_theme};
use ui::{Navigable, NavigableEntry, PopoverMenuHandle, TintColor, prelude::*};
use util::markdown::MarkdownString;
use util::rel_path::RelPath;
use util::{ResultExt, asset_str, maybe};
use uuid::Uuid;
use vim_mode_setting::VimModeSetting;
use workspace::notifications::{NotificationId, dismiss_app_notification, show_app_notification};

use workspace::{
    AppState, MultiWorkspace, NewFile, NewWindow, OpenLog, OpenPathPromptMode, Panel, Toast,
    Workspace, WorkspaceSettings, create_and_open_local_file,
    notifications::simple_message_notification::MessageNotification, open_new,
};
use workspace::{CloseProject, CloseWindow, RestoreBanner, with_active_or_new_workspace};
use workspace::{Pane, notifications::DetachAndPromptErr};
use zed_actions::{
    About, GetMerch, OpenAccountSettings, OpenBrowser, OpenDocs, OpenProjectTasks,
    OpenServerSettings, OpenSettingsFile, OpenStatusPage, OpenZedUrl, Quit,
};

const DOCS_URL: &str = "https://zed.dev/docs/";
const STATUS_URL: &str = "https://status.zed.dev";
const MERCH_URL: &str = "https://merch.zed.dev/";

pub struct CrashHandler(pub Arc<crashes::Client>);

impl gpui::Global for CrashHandler {}

actions!(
    zed,
    [
        /// Hides the application window.
        Hide,
        /// Hides all other application windows.
        HideOthers,
        /// Minimizes the current window.
        Minimize,
        /// Opens the default settings file.
        OpenDefaultSettings,
        /// Opens project-specific settings file.
        OpenProjectSettingsFile,
        /// Opens the tasks panel.
        OpenTasks,
        /// Opens debug tasks configuration.
        OpenDebugTasks,
        /// Shows the default semantic token rules (read-only).
        ShowDefaultSemanticTokenRules,
        /// Shows all hidden windows.
        ShowAll,
        /// Toggles fullscreen mode.
        ToggleFullScreen,
        /// Zooms the window.
        Zoom,
        /// Triggers a test panic for debugging.
        TestPanic,
        /// Triggers a hard crash for debugging.
        TestCrash,
    ]
);

actions!(
    dev,
    [
        /// Opens a prompt to enter a URL to open.
        OpenUrlPrompt,
        /// Dumps the current accessibility tree (the last update sent to the
        /// platform adapter) to a new buffer as JSON, for debugging what is
        /// exposed to assistive technology.
        DumpAccessibilityTree,
        /// Copies the current accessibility tree to the clipboard as JSON,
        /// without opening a buffer. See [`DumpAccessibilityTree`].
        CopyAccessibilityTree,
    ]
);

/// Serializes the window's most recent accessibility tree to JSON for the
/// `dev: dump/copy accessibility tree` actions, falling back to a friendly
/// placeholder when no tree has been built yet.
fn accessibility_tree_dump(window: &Window) -> String {
    window.debug_a11y_tree_json().unwrap_or_else(|| {
        "No accessibility tree has been built yet. The tree is only \
         produced once assistive technology (e.g. a screen reader) is \
         active for this window."
            .to_string()
    })
}

#[cfg(debug_assertions)]
actions!(
    dev,
    [
        /// Show an error on the workspace level.
        ShowWorkspaceError
    ]
);

pub fn init(cx: &mut App) {
    #[cfg(target_os = "macos")]
    cx.on_action(|_: &Hide, cx| cx.hide());
    #[cfg(target_os = "macos")]
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    #[cfg(target_os = "macos")]
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(quit);

    cx.on_action(|_: &RestoreBanner, cx| title_bar::restore_banner(cx));

    cx.observe_flag::<PanicFeatureFlag, _>({
        let mut added = false;
        move |flag, cx| {
            if added || !*flag {
                return;
            }
            added = true;
            cx.on_action(|_: &TestPanic, _| panic!("Ran the TestPanic action"))
                .on_action(|_: &TestCrash, _| {
                    unsafe extern "C" {
                        fn puts(s: *const i8);
                    }
                    unsafe {
                        puts(0xabad1d3a as *const i8);
                    }
                });
        }
    })
    .detach();

    // When Zed logs to stdout rather than the log file, avoid registering
    // handlers for both `OpenLog` and `RevealLogInFileManager`, as the log file
    // does not exist in that scenario and these actions would error.
    if !crate::stdout_is_a_pty() {
        cx.on_action(|_: &OpenLog, cx| {
            with_active_or_new_workspace(cx, |workspace, window, cx| {
                open_log_file(workspace, window, cx);
            });
        })
        .on_action(|_: &workspace::RevealLogInFileManager, cx| {
            cx.reveal_path(paths::log_file().as_path());
        });
    }

    cx.on_action(|_: &zed_actions::OpenLicenses, cx| {
        with_active_or_new_workspace(cx, |workspace, window, cx| {
            open_bundled_file(
                workspace,
                asset_str::<Assets>("licenses.md"),
                "Open Source License Attribution",
                "Markdown",
                window,
                cx,
            );
        });
    })
    .on_action(|&zed_actions::OpenKeymapFile, cx| {
        with_active_or_new_workspace(cx, |_, window, cx| {
            open_settings_file(
                paths::keymap_file(),
                || settings::initial_keymap_content().as_ref().into(),
                window,
                cx,
            );
        });
    })
    .on_action(|_: &OpenSettingsFile, cx| {
        with_active_or_new_workspace(cx, |_, window, cx| {
            open_settings_file(
                paths::settings_file(),
                || settings::initial_user_settings_content().as_ref().into(),
                window,
                cx,
            );
        });
    })
    .on_action(|_: &OpenAccountSettings, cx| {
        with_active_or_new_workspace(cx, |_, _, cx| {
            cx.open_url(&zed_urls::account_url(cx));
        });
    })
    .on_action(|_: &OpenTasks, cx| {
        with_active_or_new_workspace(cx, |_, window, cx| {
            open_settings_file(
                paths::tasks_file(),
                || settings::initial_tasks_content().as_ref().into(),
                window,
                cx,
            );
        });
    })
    .on_action(|_: &OpenDebugTasks, cx| {
        with_active_or_new_workspace(cx, |_, window, cx| {
            open_settings_file(
                paths::debug_scenarios_file(),
                || settings::initial_debug_tasks_content().as_ref().into(),
                window,
                cx,
            );
        });
    })
    .on_action(|_: &ShowDefaultSemanticTokenRules, cx| {
        with_active_or_new_workspace(cx, |workspace, window, cx| {
            open_bundled_file(
                workspace,
                settings::default_semantic_token_rules(),
                "Default Semantic Token Rules",
                "JSONC",
                window,
                cx,
            );
        });
    })
    .on_action(|_: &OpenDefaultSettings, cx| {
        with_active_or_new_workspace(cx, |workspace, window, cx| {
            open_bundled_file(
                workspace,
                settings::default_settings(),
                "Default Settings",
                "JSON",
                window,
                cx,
            );
        });
    })
    .on_action(|_: &zed_actions::OpenDefaultKeymap, cx| {
        with_active_or_new_workspace(cx, |workspace, window, cx| {
            open_bundled_file(
                workspace,
                settings::default_keymap(),
                "Default Key Bindings",
                "JSON",
                window,
                cx,
            );
        });
    })
    .on_action(|_: &About, cx| {
        open_about_window(cx);
    });
}

fn bind_on_window_closed(cx: &mut App) -> Option<gpui::Subscription> {
    #[cfg(target_os = "macos")]
    {
        WorkspaceSettings::get_global(cx)
            .on_last_window_closed
            .is_quit_app()
            .then(|| {
                cx.on_window_closed(|cx, _window_id| {
                    if cx.windows().is_empty() {
                        cx.quit();
                    }
                })
            })
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(cx.on_window_closed(|cx, _window_id| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        }))
    }
}

pub fn build_window_options(display_uuid: Option<Uuid>, cx: &mut App) -> WindowOptions {
    let display = display_uuid.and_then(|uuid| {
        cx.displays()
            .into_iter()
            .find(|display| display.uuid().ok() == Some(uuid))
    });
    let app_id = ReleaseChannel::global(cx).app_id();
    let window_decorations = match std::env::var("ZED_WINDOW_DECORATIONS") {
        Ok(val) if val == "server" => gpui::WindowDecorations::Server,
        Ok(val) if val == "client" => gpui::WindowDecorations::Client,
        _ => match WorkspaceSettings::get_global(cx).window_decorations {
            settings::WindowDecorations::Server => gpui::WindowDecorations::Server,
            settings::WindowDecorations::Client => gpui::WindowDecorations::Client,
        },
    };

    let use_system_window_tabs = WorkspaceSettings::get_global(cx).use_system_window_tabs;

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    static APP_ICON: std::sync::LazyLock<Option<std::sync::Arc<image::RgbaImage>>> =
        std::sync::LazyLock::new(|| {
            // this shouldn't fail since decode is checked in build.rs
            const BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/app_icon.png"));
            util::maybe!({
                let image = image::ImageReader::new(std::io::Cursor::new(BYTES))
                    .with_guessed_format()?
                    .decode()?
                    .into();
                anyhow::Ok(Arc::new(image))
            })
            .log_err()
        });

    WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: None,
            appears_transparent: true,
            traffic_light_position: Some(point(px(9.0), px(9.0))),
        }),
        window_bounds: None,
        focus: false,
        show: false,
        kind: WindowKind::Normal,
        is_movable: true,
        // Zed draws its own titlebar and moves the window via [`Window::start_window_move`],
        // so on macOS AppKit should not own titlebar dragging. This avoids the titlebar
        // click delay from AppKit's drag disambiguation (first observed on macOS 27) while
        // keeping the window movable and the Window-menu tiling items enabled. No-op on
        // other platforms.
        app_owns_titlebar_drag: true,
        display_id: display.map(|display| display.id()),
        window_background: cx.theme().window_background_appearance(),
        app_id: Some(app_id.to_owned()),
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        icon: APP_ICON.as_ref().cloned(),
        window_decorations: Some(window_decorations),
        window_min_size: Some(gpui::Size {
            width: px(360.0),
            height: px(240.0),
        }),
        tabbing_identifier: if use_system_window_tabs {
            Some(String::from("zed"))
        } else {
            None
        },
        use_display_p3: WorkspaceSettings::get_global(cx).use_display_p3,
        ..Default::default()
    }
}

pub fn initialize_workspace(app_state: Arc<AppState>, cx: &mut App) {
    let mut _on_close_subscription = bind_on_window_closed(cx);
    cx.observe_global::<SettingsStore>(move |cx| {
        // A 1.92 regression causes unused-assignment to trigger on this variable.
        _ = _on_close_subscription.is_some();
        _on_close_subscription = bind_on_window_closed(cx);
    })
    .detach();

    init_cursor_hide_mode(cx);
    init_app_appearance(cx);
    init_reduce_motion(cx);
    init_global_config_error_notifications(cx);

    cx.observe_new(|_multi_workspace: &mut MultiWorkspace, window, cx| {
        let Some(window) = window else {
            return;
        };

        #[cfg(feature = "track-project-leak")]
        {
            let multi_workspace_handle = cx.weak_entity();
            let workspace_handle = _multi_workspace.workspace().downgrade();
            let project_handle = _multi_workspace.workspace().read(cx).project().downgrade();
            let window_id_2 = window.window_handle().window_id();
            cx.on_window_closed(move |cx, window_id| {
                let multi_workspace_handle = multi_workspace_handle.clone();
                let workspace_handle = workspace_handle.clone();
                let project_handle = project_handle.clone();
                if window_id != window_id_2 {
                    return;
                }
                cx.spawn(async move |cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(1500))
                        .await;

                    multi_workspace_handle.assert_released();
                    workspace_handle.assert_released();
                    project_handle.assert_released();
                })
                .detach();
            })
            .detach();
        }

        cx.spawn_in(window, async move |_this, cx| {
            const TELEMETRY_INTERVAL: std::time::Duration = std::time::Duration::from_mins(5);
            loop {
                cx.background_executor().timer(TELEMETRY_INTERVAL).await;
                if cx
                    .update(|window, cx| {
                        input_latency_ui::report_input_latency_telemetry(window, cx);
                        input_latency_ui::report_frame_duration_telemetry(window, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        let multi_workspace_handle = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            multi_workspace_handle
                .update(cx, |multi_workspace, cx| {
                    // We'll handle closing asynchronously
                    multi_workspace.close_window(&CloseWindow, window, cx);
                    false
                })
                .unwrap_or(true)
        });

        let window_handle = window.window_handle();
        let multi_workspace_handle = cx.entity();
        cx.subscribe_in(
            &multi_workspace_handle,
            window,
            |this, _multi_workspace, event: &workspace::MultiWorkspaceEvent, window, cx| {
                let workspace::MultiWorkspaceEvent::ActiveWorkspaceChanged { source_workspace } =
                    event
                else {
                    return;
                };

                let active_workspace = this.workspace().clone();
                let source_workspace = source_workspace.clone();
                active_workspace.update(cx, |workspace, cx| {
                    if let Some(ref source) = source_workspace {
                        if let Some(panel) = workspace.panel::<agent_ui::AgentPanel>(cx) {
                            panel.update(cx, |panel, cx| {
                                panel.initialize_from_source_workspace_if_needed(
                                    source.clone(),
                                    window,
                                    cx,
                                );
                            });
                        }
                    }

                    ensure_agent_panel_for_workspace(workspace, source_workspace, window, cx)
                        .detach_and_log_err(cx);
                });
            },
        )
        .detach();

        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    let sidebar =
                        cx.new(|cx| Sidebar::new(multi_workspace_handle.clone(), window, cx));
                    multi_workspace_handle.update(cx, |multi_workspace, cx| {
                        multi_workspace.register_sidebar(sidebar, cx);
                    });
                })
                .ok();
        });
    })
    .detach();

    cx.observe_new(move |workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };

        let workspace_handle = cx.entity();
        let center_pane = workspace.active_pane().clone();
        initialize_pane(workspace, &center_pane, window, cx);

        cx.subscribe_in(&workspace_handle, window, {
            move |workspace, _, event, window, cx| match event {
                workspace::Event::PaneAdded(pane) => {
                    initialize_pane(workspace, pane, window, cx);
                }
                workspace::Event::OpenBundledFile {
                    text,
                    title,
                    language,
                } => open_bundled_file(workspace, text.clone(), title, language, window, cx),
                _ => {}
            }
        })
        .detach();

        #[cfg(not(any(test, target_os = "macos")))]
        initialize_file_watcher(workspace.app_state().fs.as_ref(), window, cx);

        if let Some(specs) = window.gpu_specs() {
            log::info!("Using GPU: {:?}", specs);
            show_software_emulation_warning_if_needed(specs.clone(), window, cx);
            if let Some(crash_client) = cx.try_global::<CrashHandler>() {
                crashes::set_gpu_info(&crash_client.0, specs);
            }
        }

        let edit_prediction_menu_handle = PopoverMenuHandle::default();
        let edit_prediction_ui = cx.new(|cx| {
            edit_prediction_ui::EditPredictionButton::new(
                app_state.fs.clone(),
                app_state.user_store.clone(),
                edit_prediction_menu_handle.clone(),
                workspace.project().clone(),
                cx,
            )
        });
        workspace.register_action({
            move |_, _: &edit_prediction_ui::ToggleMenu, window, cx| {
                edit_prediction_menu_handle.toggle(window, cx);
            }
        });

        let search_button = cx.new(|_| search::search_status_button::SearchButton::new());
        let diagnostic_summary =
            cx.new(|cx| diagnostics::items::DiagnosticIndicator::new(workspace, cx));
        let active_file_name = cx.new(|_| workspace::active_file_name::ActiveFileName::new());
        let activity_indicator = activity_indicator::ActivityIndicator::new(workspace, window, cx);
        let active_buffer_encoding =
            cx.new(|_| encoding_selector::ActiveBufferEncoding::new(workspace));
        let active_buffer_language =
            cx.new(|_| language_selector::ActiveBufferLanguage::new(workspace));
        let active_toolchain_language =
            cx.new(|cx| toolchain_selector::ActiveToolchain::new(workspace, window, cx));
        let vim_mode_indicator = cx.new(|cx| vim::ModeIndicator::new(window, cx));
        let pending_keystrokes_indicator =
            cx.new(|cx| which_key::PendingKeystrokesIndicator::new(window, cx));
        let image_info = cx.new(|_cx| ImageInfo::new(workspace));

        let lsp_button_menu_handle = PopoverMenuHandle::default();
        let lsp_button =
            cx.new(|cx| LspButton::new(workspace, lsp_button_menu_handle.clone(), window, cx));
        workspace.register_action({
            move |_, _: &lsp_button::ToggleMenu, window, cx| {
                lsp_button_menu_handle.toggle(window, cx);
            }
        });

        let cursor_position =
            cx.new(|_| go_to_line::cursor_position::CursorPosition::new(workspace));
        let line_ending_indicator =
            cx.new(|_| line_ending_selector::LineEndingIndicator::default());
        let git_blame_status = cx.new(|_| git_ui::GitBlameStatus::default());
        let merge_conflict_indicator =
            cx.new(|cx| git_ui::MergeConflictIndicator::new(workspace, cx));
        workspace.status_bar().update(cx, |status_bar, cx| {
            status_bar.add_left_item(search_button, window, cx);
            status_bar.add_left_item(lsp_button, window, cx);
            status_bar.add_left_item(diagnostic_summary, window, cx);
            status_bar.add_left_item(active_file_name, window, cx);
            status_bar.add_left_item(git_blame_status, window, cx);
            status_bar.add_left_item(merge_conflict_indicator, window, cx);
            status_bar.add_left_item(activity_indicator, window, cx);
            status_bar.add_right_item(edit_prediction_ui, window, cx);
            status_bar.add_right_item(active_buffer_encoding, window, cx);
            status_bar.add_right_item(active_buffer_language, window, cx);
            status_bar.add_right_item(active_toolchain_language, window, cx);
            status_bar.add_right_item(line_ending_indicator, window, cx);
            status_bar.add_right_item(cursor_position, window, cx);
            status_bar.add_right_item(image_info, window, cx);
            // Keep these last so they stay leftmost and can change without moving the other items.
            status_bar.add_right_item(vim_mode_indicator, window, cx);
            status_bar.add_right_item(pending_keystrokes_indicator, window, cx);
        });

        let panels_task = initialize_panels(window, cx);
        workspace.set_panels_task(panels_task);
        register_actions(app_state.clone(), workspace, window, cx);

        if !workspace.has_active_modal(window, cx) {
            workspace.focus_handle(cx).focus(window, cx);
        }
    })
    .detach();
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[allow(unused)]
fn initialize_file_watcher(fs: &dyn Fs, window: &mut Window, cx: &mut Context<Workspace>) {
    if let Err(e) = fs.start_native_watcher() {
        let message = format!(
            db::indoc! {r#"
            inotify_init returned {}

            This may be due to system-wide limits on inotify instances. For troubleshooting see: https://zed.dev/docs/linux
            "#},
            e
        );
        let prompt = window.prompt(
            PromptLevel::Critical,
            "Could not start inotify",
            Some(&message),
            &["Troubleshoot and Quit"],
            cx,
        );
        cx.spawn(async move |_, cx| {
            if prompt.await == Ok(0) {
                cx.update(|cx| {
                    cx.open_url("https://zed.dev/docs/linux#could-not-start-inotify");
                    cx.quit();
                });
            }
        })
        .detach()
    }
}

#[cfg(target_os = "windows")]
#[allow(unused)]
fn initialize_file_watcher(fs: &dyn Fs, window: &mut Window, cx: &mut Context<Workspace>) {
    if let Err(e) = fs.start_native_watcher() {
        let message = format!(
            db::indoc! {r#"
            ReadDirectoryChangesW initialization failed: {}

            This may occur on network filesystems and WSL paths. For troubleshooting see: https://zed.dev/docs/windows
            "#},
            e
        );
        let prompt = window.prompt(
            PromptLevel::Critical,
            "Could not start ReadDirectoryChangesW",
            Some(&message),
            &["Troubleshoot and Quit"],
            cx,
        );
        cx.spawn(async move |_, cx| {
            if prompt.await == Ok(0) {
                cx.update(|cx| {
                    cx.open_url("https://zed.dev/docs/windows");
                    cx.quit()
                });
            }
        })
        .detach()
    }
}

fn show_software_emulation_warning_if_needed(
    specs: gpui::GpuSpecs,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if specs.is_software_emulated && std::env::var("ZED_ALLOW_EMULATED_GPU").is_err() {
        let (graphics_api, docs_url, open_url) = if cfg!(target_os = "windows") {
            (
                "DirectX",
                "https://zed.dev/docs/windows",
                "https://zed.dev/docs/windows",
            )
        } else {
            (
                "Vulkan",
                "https://zed.dev/docs/linux",
                "https://zed.dev/docs/linux#zed-fails-to-open-windows",
            )
        };
        let message = format!(
            db::indoc! {r#"
            Zed uses {} for rendering and requires a compatible GPU.

            Currently you are using a software emulated GPU ({}) which
            will result in awful performance.

            For troubleshooting see: {}
            Set ZED_ALLOW_EMULATED_GPU=1 env var to permanently override.
            "#},
            graphics_api, specs.device_name, docs_url
        );
        let prompt = window.prompt(
            PromptLevel::Critical,
            "Unsupported GPU",
            Some(&message),
            &["Skip", "Troubleshoot and Quit"],
            cx,
        );
        cx.spawn(async move |_, cx| {
            if prompt.await == Ok(1) {
                cx.update(|cx| {
                    cx.open_url(open_url);
                    cx.quit();
                });
            }
        })
        .detach()
    }
}

fn initialize_panels(window: &mut Window, cx: &mut Context<Workspace>) -> Task<anyhow::Result<()>> {
    cx.spawn_in(window, async move |workspace_handle, cx| {
        let project_panel = ProjectPanel::load(workspace_handle.clone(), cx.clone());
        let outline_panel = OutlinePanel::load(workspace_handle.clone(), cx.clone());
        let terminal_panel = TerminalPanel::load(workspace_handle.clone(), cx.clone());
        let git_panel = GitPanel::load(workspace_handle.clone(), cx.clone());
        let channels_panel =
            collab_ui::collab_panel::CollabPanel::load(workspace_handle.clone(), cx.clone());
        let debug_panel = DebugPanel::load(workspace_handle.clone(), cx);

        async fn add_panel_when_ready(
            panel_task: impl Future<Output = anyhow::Result<Entity<impl workspace::Panel>>> + 'static,
            workspace_handle: WeakEntity<Workspace>,
            mut cx: gpui::AsyncWindowContext,
        ) {
            if let Some(panel) = panel_task.await.context("failed to load panel").log_err()
            {
                workspace_handle
                    .update_in(&mut cx, |workspace, window, cx| {
                        workspace.add_panel(panel, window, cx);
                    })
                    .log_err();
            }
        }

        futures::join!(
            add_panel_when_ready(project_panel, workspace_handle.clone(), cx.clone()),
            add_panel_when_ready(outline_panel, workspace_handle.clone(), cx.clone()),
            add_panel_when_ready(terminal_panel, workspace_handle.clone(), cx.clone()),
            add_panel_when_ready(git_panel, workspace_handle.clone(), cx.clone()),
            add_panel_when_ready(channels_panel, workspace_handle.clone(), cx.clone()),
            add_panel_when_ready(debug_panel, workspace_handle.clone(), cx.clone()),
            initialize_agent_panel(workspace_handle.clone(), cx.clone()).map(|r| r.log_err()),
        );

        workspace_handle.update(cx, |workspace, cx| {
            workspace.finish_dock_restoration(cx);
        })?;

        anyhow::Ok(())
    })
}

fn setup_or_teardown_ai_panel<P: Panel>(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    load_panel: impl FnOnce(
        WeakEntity<Workspace>,
        AsyncWindowContext,
    ) -> Task<anyhow::Result<Entity<P>>>
    + 'static,
) -> Task<anyhow::Result<()>> {
    let disable_ai = SettingsStore::global(cx)
        .get::<DisableAiSettings>(None)
        .disable_ai
        || cfg!(test);
    let existing_panel = workspace.panel::<P>(cx);
    match (disable_ai, existing_panel) {
        (false, None) => cx.spawn_in(window, async move |workspace, cx| {
            let panel = load_panel(workspace.clone(), cx.clone()).await?;
            workspace.update_in(cx, |workspace, window, cx| {
                let disable_ai = SettingsStore::global(cx)
                    .get::<DisableAiSettings>(None)
                    .disable_ai;
                let have_panel = workspace.panel::<P>(cx).is_some();
                if !disable_ai && !have_panel {
                    workspace.add_panel(panel, window, cx);
                }
            })
        }),
        (true, Some(existing_panel)) => {
            workspace.remove_panel::<P>(&existing_panel, window, cx);
            Task::ready(Ok(()))
        }
        _ => Task::ready(Ok(())),
    }
}

fn ensure_agent_panel_for_workspace(
    workspace: &mut Workspace,
    source_workspace: Option<WeakEntity<Workspace>>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<anyhow::Result<()>> {
    let task = setup_or_teardown_ai_panel(workspace, window, cx, move |workspace, cx| {
        agent_ui::AgentPanel::load(workspace, cx)
    });

    cx.spawn_in(window, async move |workspace, cx| {
        task.await?;
        workspace.update_in(cx, |workspace, window, cx| {
            if let Some(source_workspace) = source_workspace.clone()
                && let Some(panel) = workspace.panel::<agent_ui::AgentPanel>(cx)
            {
                panel.update(cx, |panel, cx| {
                    panel.initialize_from_source_workspace_if_needed(source_workspace, window, cx);
                });
            }
        })
    })
}

async fn initialize_agent_panel(
    workspace_handle: WeakEntity<Workspace>,
    mut cx: AsyncWindowContext,
) -> anyhow::Result<()> {
    workspace_handle
        .update_in(&mut cx, |workspace, window, cx| {
            ensure_agent_panel_for_workspace(workspace, None, window, cx)
        })?
        .await?;

    workspace_handle.update_in(&mut cx, |workspace, window, cx| {
        cx.observe_global_in::<SettingsStore>(window, move |workspace, window, cx| {
            ensure_agent_panel_for_workspace(workspace, None, window, cx).detach_and_log_err(cx);
        })
        .detach();

        // Register the actions that are shared between `assistant` and `assistant2`.
        //
        // We need to do this here instead of within the individual `init`
        // functions so that we only register the actions once.
        //
        // Once we ship `assistant2` we can push this back down into `agent::agent_panel::init`.
        if !cfg!(test) {
            workspace
                .register_action(agent_ui::AgentPanel::toggle_focus)
                .register_action(agent_ui::AgentPanel::focus)
                .register_action(agent_ui::AgentPanel::toggle)
                .register_action(agent_ui::InlineAssistant::inline_assist);
        }
    })?;

    anyhow::Ok(())
}

fn register_actions(
    app_state: Arc<AppState>,
    workspace: &mut Workspace,
    _: &mut Window,
    cx: &mut Context<Workspace>,
) {
    workspace
        .register_action(|_, _: &OpenDocs, _, cx| cx.open_url(DOCS_URL))
        .register_action(|_, _: &OpenStatusPage, _, cx| cx.open_url(STATUS_URL))
        .register_action(|_, _: &GetMerch, _, cx| cx.open_url(MERCH_URL))
        .register_action(
            |workspace: &mut Workspace,
             _: &input_latency_ui::DumpInputLatencyHistogram,
             window: &mut Window,
             cx: &mut Context<Workspace>| {
                let project = workspace.project().clone();
                // In a collab session the report buffer is visible to other
                // participants, so attribute the data to this user's machine.
                let reported_by = if project.read(cx).is_shared()
                    || project.read(cx).is_via_collab()
                {
                    workspace
                        .user_store()
                        .read(cx)
                        .current_user()
                        .map(|user| user.username.to_string())
                } else {
                    None
                };
                let report_data = input_latency_ui::snapshot_input_latency_report(
                    window,
                    reported_by,
                    cx,
                );
                cx.spawn_in(window, async move |workspace, cx| {
                    let report = cx
                        .background_spawn(async move {
                            input_latency_ui::format_input_latency_report(&report_data)
                        })
                        .await;
                    let buffer = project
                        .update(cx, |project, cx| project.create_buffer(None, true, cx))
                        .await?;
                    buffer.update(cx, |buffer, cx| {
                        buffer.set_text(report, cx);
                    });
                    workspace.update_in(cx, |workspace, window, cx| {
                        let editor = cx
                            .new(|cx| Editor::for_buffer(buffer, Some(project), window, cx));
                        workspace
                            .add_item_to_active_pane(Box::new(editor), None, true, window, cx);
                    })
                })
                .detach_and_log_err(cx);
            },
        )
        .register_action(
            |workspace: &mut Workspace,
             _: &DumpAccessibilityTree,
             window: &mut Window,
             cx: &mut Context<Workspace>| {
                let json = accessibility_tree_dump(window);
                let language = workspace.app_state().languages.language_for_name("JSON");
                let project = workspace.project().clone();
                cx.spawn_in(window, async move |workspace, cx| {
                    let language = language.await.log_err();
                    let buffer = project
                        .update(cx, |project, cx| {
                            project.create_buffer(language, true, cx)
                        })
                        .await?;
                    buffer.update(cx, |buffer, cx| {
                        buffer.set_text(json, cx);
                    });
                    workspace.update_in(cx, |workspace, window, cx| {
                        let title = "Accessibility Tree".to_string();
                        let buffer = cx.new(|cx| {
                            MultiBuffer::singleton(buffer, cx).with_title(title.clone())
                        });
                        let editor = cx.new(|cx| {
                            let mut editor = Editor::for_multibuffer(
                                buffer,
                                Some(project),
                                window,
                                cx,
                            );
                            editor.set_breadcrumb_header(title);
                            editor
                        });
                        workspace.add_item_to_active_pane(
                            Box::new(editor),
                            None,
                            true,
                            window,
                            cx,
                        );
                    })
                })
                .detach_and_log_err(cx);
            },
        )
        .register_action(
            |_workspace: &mut Workspace,
             _: &CopyAccessibilityTree,
             window: &mut Window,
             cx: &mut Context<Workspace>| {
                let json = accessibility_tree_dump(window);
                cx.write_to_clipboard(ClipboardItem::new_string(json));
            },
        )
        .register_action(|_, _: &Minimize, window, _| {
            window.minimize_window();
        })
        .register_action(|_, _: &Zoom, window, _| {
            window.zoom_window();
        })
        .register_action(|_, _: &ToggleFullScreen, window, cx| {
            let use_simple_fullscreen = PlatformStyle::platform() == PlatformStyle::Mac
                && (window.is_simple_fullscreen()
                    || (!window.is_fullscreen()
                        && WorkspaceSettings::get_global(cx).fullscreen_mode
                            == settings::FullscreenMode::Simple));
            if use_simple_fullscreen {
                window.toggle_simple_fullscreen();
            } else {
                window.toggle_fullscreen();
            }
        })
        .register_action(|_, _: &zed_actions::dev::ToggleFpsOverlay, window, _| {
            window.cycle_debug_frame_overlay_mode();
        })
        .register_action(
            |_, _: &zed_actions::dev::ResetFrameOverlayStats, window, _| {
                window.reset_debug_frame_overlay_stats();
            },
        )
        .register_action(|_, action: &OpenZedUrl, _, cx| {
            OpenListener::global(cx).open(RawOpenRequest {
                urls: vec![String::from(&*action.url)],
                ..Default::default()
            })
        })
        .register_action(|workspace, _: &OpenUrlPrompt, window, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                open_url_modal::OpenUrlModal::new(window, cx)
            });
        })
        .register_action(|workspace, action: &OpenBrowser, _window, cx| {
            // Parse and validate the URL to ensure it's properly formatted
            match url::Url::parse(&action.url) {
                Ok(parsed_url) => {
                    // Use the parsed URL's string representation which is properly escaped
                    cx.open_url(parsed_url.as_str());
                }
                Err(e) => {
                    workspace.show_error(
                        format!(
                            "Opening this URL in a browser failed because the URL is invalid: {}\n\nError was: {e}",
                            action.url
                        ),
                        cx,
                    );
                }
            }
        })
        .register_action(|workspace, action: &workspace::Open, window, cx| {
            telemetry::event!("Project Opened");
            workspace::prompt_for_open_path_and_open(
                workspace,
                workspace.app_state().clone(),
                PathPromptOptions {
                    files: true,
                    directories: true,
                    multiple: true,
                    prompt: None,
                },
                if action.create_new_window.unwrap_or_else(|| {
                    WorkspaceSettings::get_global(cx).default_open_behavior
                        == DefaultOpenBehavior::NewWindow
                }) {
                    OpenPathPromptMode::NewWindow
                } else {
                    OpenPathPromptMode::CurrentWindow
                },
                window,
                cx,
            );
        })
        .register_action(|workspace, _: &workspace::OpenFiles, window, cx| {
            let directories = cx.can_select_mixed_files_and_dirs();
            workspace::prompt_for_open_path_and_open(
                workspace,
                workspace.app_state().clone(),
                PathPromptOptions {
                    files: true,
                    directories,
                    multiple: true,
                    prompt: None,
                },
                if WorkspaceSettings::get_global(cx).default_open_behavior
                    == DefaultOpenBehavior::NewWindow
                {
                    OpenPathPromptMode::NewWindow
                } else {
                    OpenPathPromptMode::CurrentWindow
                },
                window,
                cx,
            );
        })
        .register_action(|workspace, action: &zed_actions::OpenRemote, window, cx| {
            if !action.from_existing_connection {
                cx.propagate();
                return;
            }
            // You need existing remote connection to open it this way
            if workspace.project().read(cx).is_local() {
                return;
            }
            let create_new_window = action.create_new_window.unwrap_or_else(|| {
                matches!(
                    WorkspaceSettings::get_global(cx).default_open_behavior,
                    DefaultOpenBehavior::NewWindow
                )
            });
            telemetry::event!("Project Opened");
            let paths = workspace.prompt_for_open_path(
                PathPromptOptions {
                    files: true,
                    directories: true,
                    multiple: true,
                    prompt: None,
                },
                DirectoryLister::Project(workspace.project().clone()),
                if create_new_window {
                    OpenPathPromptMode::NewWindow
                } else {
                    OpenPathPromptMode::CurrentWindow
                },
                window,
                cx,
            );
            cx.spawn_in(window, async move |this, cx| {
                let Some(result) = paths.await.log_err().flatten() else {
                    return;
                };
                if let Some(task) = this
                    .update_in(cx, |this, window, cx| {
                        open_new_ssh_project_from_project(
                            this,
                            result.paths,
                            result.open_in_new_window,
                            window,
                            cx,
                        )
                    })
                    .log_err()
                {
                    task.await.log_err();
                }
            })
            .detach()
        })
        .register_action({
            let fs = app_state.fs.clone();
            move |_, action: &zed_actions::IncreaseUiFontSize, _window, cx| {
                if action.persist {
                    update_settings_file(fs.clone(), cx, move |settings, cx| {
                        let ui_font_size = ThemeSettings::get_global(cx).ui_font_size(cx) + px(1.0);
                        let _ = settings
                            .theme
                            .ui_font_size
                            .insert(f32::from(theme_settings::clamp_font_size(ui_font_size)).into());
                    });
                } else {
                    theme_settings::adjust_ui_font_size(cx, |size| size + px(1.0));
                }
            }
        })
        .register_action({
            let fs = app_state.fs.clone();
            move |_, action: &zed_actions::DecreaseUiFontSize, _window, cx| {
                if action.persist {
                    update_settings_file(fs.clone(), cx, move |settings, cx| {
                        let ui_font_size = ThemeSettings::get_global(cx).ui_font_size(cx) - px(1.0);
                        let _ = settings
                            .theme
                            .ui_font_size
                            .insert(f32::from(theme_settings::clamp_font_size(ui_font_size)).into());
                    });
                } else {
                    theme_settings::adjust_ui_font_size(cx, |size| size - px(1.0));
                }
            }
        })
        .register_action({
            let fs = app_state.fs.clone();
            move |_, action: &zed_actions::ResetUiFontSize, _window, cx| {
                if action.persist {
                    update_settings_file(fs.clone(), cx, move |settings, _| {
                        settings.theme.ui_font_size = None;
                    });
                } else {
                    theme_settings::reset_ui_font_size(cx);
                }
            }
        })
        .register_action({
            let fs = app_state.fs.clone();
            move |_, action: &zed_actions::IncreaseBufferFontSize, _window, cx| {
                if action.persist {
                    update_settings_file(fs.clone(), cx, move |settings, cx| {
                        let buffer_font_size =
                            ThemeSettings::get_global(cx).buffer_font_size(cx) + px(1.0);
                        let _ = settings
                            .theme
                            .buffer_font_size
                            .insert(f32::from(theme_settings::clamp_font_size(buffer_font_size)).into());
                    });
                } else {
                    theme_settings::increase_buffer_font_size(cx);
                }
            }
        })
        .register_action({
            let fs = app_state.fs.clone();
            move |_, action: &zed_actions::DecreaseBufferFontSize, _window, cx| {
                if action.persist {
                    update_settings_file(fs.clone(), cx, move |settings, cx| {
                        let buffer_font_size =
                            ThemeSettings::get_global(cx).buffer_font_size(cx) - px(1.0);
                        let _ = settings
                            .theme
                            .buffer_font_size
                            .insert(f32::from(theme_settings::clamp_font_size(buffer_font_size)).into());
                    });
                } else {
                    theme_settings::decrease_buffer_font_size(cx);
                }
            }
        })
        .register_action({
            let fs = app_state.fs.clone();
            move |_, action: &zed_actions::ResetBufferFontSize, _window, cx| {
                if action.persist {
                    update_settings_file(fs.clone(), cx, move |settings, _| {
                        settings.theme.buffer_font_size = None;
                    });
                } else {
                    theme_settings::reset_buffer_font_size(cx);
                }
            }
        })
        .register_action({
            let fs = app_state.fs.clone();
            move |_, action: &zed_actions::ResetAllZoom, _window, cx| {
                if action.persist {
                    update_settings_file(fs.clone(), cx, move |settings, _| {
                        settings.theme.ui_font_size = None;
                        settings.theme.buffer_font_size = None;
                        settings.theme.agent_ui_font_size = None;
                        settings.theme.agent_buffer_font_size = None;
                    });
                } else {
                    theme_settings::reset_ui_font_size(cx);
                    theme_settings::reset_buffer_font_size(cx);
                    theme_settings::reset_agent_ui_font_size(cx);
                    theme_settings::reset_agent_buffer_font_size(cx);
                }
            }
        })
        .register_action(|_, _: &install_cli::RegisterZedScheme, window, cx| {
            cx.spawn_in(window, async move |workspace, cx| {
                install_cli::register_zed_scheme(cx).await?;
                workspace.update_in(cx, |workspace, _, cx| {
                    struct RegisterZedScheme;

                    workspace.show_toast(
                        Toast::new(
                            NotificationId::unique::<RegisterZedScheme>(),
                            format!(
                                "zed:// links will now open in {}.",
                                ReleaseChannel::global(cx).display_name()
                            ),
                        ),
                        cx,
                    )
                })?;
                Ok(())
            })
            .detach_and_prompt_err(
                "Error registering zed:// scheme",
                window,
                cx,
                |_, _, _| None,
            );
        })
        .register_action(open_project_settings_file)
        .register_action(open_project_tasks_file)
        .register_action(open_worktree_setup_tasks_file)
        .register_action(open_project_debug_tasks_file)
        .register_action(
            |workspace: &mut Workspace,
             _: &zed_actions::project_panel::ToggleFocus,
             window: &mut Window,
             cx: &mut Context<Workspace>| {
                workspace.toggle_panel_focus::<ProjectPanel>(window, cx);
            },
        )
        .register_action(
            |workspace: &mut Workspace,
             _: &outline_panel::ToggleFocus,
             window: &mut Window,
             cx: &mut Context<Workspace>| {
                workspace.toggle_panel_focus::<OutlinePanel>(window, cx);
            },
        )
        .register_action(
            |workspace: &mut Workspace,
             _: &collab_ui::collab_panel::ToggleFocus,
             window: &mut Window,
             cx: &mut Context<Workspace>| {
                workspace.toggle_panel_focus::<collab_ui::collab_panel::CollabPanel>(window, cx);
            },
        )
        .register_action(
            |workspace: &mut Workspace,
             _: &terminal_panel::ToggleFocus,
             window: &mut Window,
             cx: &mut Context<Workspace>| {
                workspace.toggle_panel_focus::<TerminalPanel>(window, cx);
            },
        )
        .register_action({
            let app_state = app_state.clone();
            move |_, _: &NewWindow, _, cx| {
                open_new(
                    Default::default(),
                    app_state.clone(),
                    cx,
                    |workspace, window, cx| {
                        cx.activate(true);
                        initialize_new_window(workspace, window, cx);
                    },
                )
                .detach();
            }
        })
        .register_action({
            move |workspace, _: &CloseProject, window, cx| {
                let Some(window_handle) = window.window_handle().downcast::<MultiWorkspace>() else {
                    return;
                };
                let old_group_key = workspace.project_group_key(cx);
                cx.spawn_in(window, async move |_, cx| {
                    let task = window_handle.update(cx, |multi_workspace, window, cx| {
                        multi_workspace.remove_project_group(&old_group_key, window, cx)
                    })?;
                    task.await?;
                    anyhow::Ok(())
                })
                .detach_and_log_err(cx);
            }
        })
        .register_action({
            let app_state = app_state.clone();
            move |_, _: &NewFile, _, cx| {
                open_new(
                    Default::default(),
                    app_state.clone(),
                    cx,
                    |workspace, window, cx| {
                        Editor::new_file(workspace, &Default::default(), window, cx)
                    },
                )
                .detach_and_log_err(cx);
            }
        });

    #[cfg(not(target_os = "windows"))]
    workspace.register_action(install_cli);

    if workspace.project().read(cx).is_via_remote_server() {
        workspace.register_action({
            move |workspace, _: &OpenServerSettings, window, cx| {
                let open_server_settings = workspace
                    .project()
                    .update(cx, |project, cx| project.open_server_settings(cx));

                cx.spawn_in(window, async move |workspace, cx| {
                    let buffer = open_server_settings.await?;

                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            workspace.open_path(
                                buffer
                                    .read(cx)
                                    .project_path(cx)
                                    .expect("Settings file must have a location"),
                                None,
                                true,
                                window,
                                cx,
                            )
                        })?
                        .await?;

                    anyhow::Ok(())
                })
                .detach_and_log_err(cx);
            }
        });
    }

    workspace.register_action(sidebar::dump_workspace_info);

    #[cfg(debug_assertions)]
    workspace.register_action(|workspace, _: &ShowWorkspaceError, _, cx| {
        struct DebugError;
        struct SecondDebugError;

        impl WorkspaceError for DebugError {
            fn primary_message(&self) -> SharedString {
                SharedString::new_static(
                    "Error: Prepare rename via rust-analyzer failed: No references found at position",
                )
            }

            fn severity(&self) -> ErrorSeverity {
                ErrorSeverity::Warning
            }

            fn primary_action(&self) -> ErrorAction {
                ErrorAction::dismiss()
            }
        }

        impl WorkspaceError for SecondDebugError {
            fn primary_message(&self) -> SharedString {
                SharedString::new_static("This is some error to ignore.")
            }

            fn severity(&self) -> ErrorSeverity {
                ErrorSeverity::Error
            }

            fn primary_action(&self) -> ErrorAction {
                ErrorAction::dismiss()
            }
        }

        workspace.show_error(DebugError, cx);
        workspace.show_error(SecondDebugError, cx);
    });
}

fn initialize_pane(
    workspace: &Workspace,
    pane: &Entity<Pane>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let workspace_handle = cx.weak_entity();
    pane.update(cx, |pane, cx| {
        pane.toolbar().update(cx, |toolbar, cx| {
            let multibuffer_hint = cx.new(|_| MultibufferHint::new());
            toolbar.add_item(multibuffer_hint, window, cx);
            let solo_diff_style_toolbar = cx.new(SoloDiffStyleToolbar::new);
            toolbar.add_item(solo_diff_style_toolbar, window, cx);
            let file_diff_style_toolbar = cx.new(FileDiffStyleToolbar::new);
            toolbar.add_item(file_diff_style_toolbar, window, cx);
            let breadcrumbs = cx.new(|_| Breadcrumbs::new());
            toolbar.add_item(breadcrumbs, window, cx);
            let buffer_search_bar = cx.new(|cx| {
                search::BufferSearchBar::new(
                    Some(workspace.project().read(cx).languages().clone()),
                    window,
                    cx,
                )
            });
            toolbar.add_item(buffer_search_bar.clone(), window, cx);
            let quick_action_bar =
                cx.new(|cx| QuickActionBar::new(buffer_search_bar, workspace, cx));
            toolbar.add_item(quick_action_bar, window, cx);
            let diagnostic_editor_controls = cx.new(|_| diagnostics::ToolbarControls::new());
            toolbar.add_item(diagnostic_editor_controls, window, cx);
            let project_search_bar = cx.new(|_| ProjectSearchBar::new());
            toolbar.add_item(project_search_bar, window, cx);
            let lsp_log_item = cx.new(|_| LspLogToolbarItemView::new());
            toolbar.add_item(lsp_log_item, window, cx);
            let dap_log_item = cx.new(|_| debugger_tools::DapLogToolbarItemView::new());
            toolbar.add_item(dap_log_item, window, cx);
            let acp_tools_item = cx.new(|_| acp_tools::AcpToolsToolbarItemView::new());
            toolbar.add_item(acp_tools_item, window, cx);
            let telemetry_log_item =
                cx.new(|cx| telemetry_log::TelemetryLogToolbarItemView::new(window, cx));
            toolbar.add_item(telemetry_log_item, window, cx);
            let syntax_tree_item = cx.new(|_| language_tools::SyntaxTreeToolbarItemView::new());
            toolbar.add_item(syntax_tree_item, window, cx);
            let migration_banner =
                cx.new(|inner_cx| MigrationBanner::new(workspace_handle.clone(), inner_cx));
            toolbar.add_item(migration_banner, window, cx);
            let highlights_tree_item =
                cx.new(|_| language_tools::HighlightsTreeToolbarItemView::new());
            toolbar.add_item(highlights_tree_item, window, cx);
            let project_diff_toolbar = cx.new(|cx| ProjectDiffToolbar::new(workspace, cx));
            toolbar.add_item(project_diff_toolbar, window, cx);
            let staged_diff_toolbar = cx.new(|cx| StagedDiffToolbar::new(workspace, cx));
            toolbar.add_item(staged_diff_toolbar, window, cx);
            let unstaged_diff_toolbar = cx.new(|cx| UnstagedDiffToolbar::new(workspace, cx));
            toolbar.add_item(unstaged_diff_toolbar, window, cx);
            let branch_diff_toolbar = cx.new(BranchDiffToolbar::new);
            toolbar.add_item(branch_diff_toolbar, window, cx);
            let solo_diff_git_toolbar = cx.new(SoloDiffGitToolbar::new);
            toolbar.add_item(solo_diff_git_toolbar, window, cx);
            let commit_view_toolbar = cx.new(|_| CommitViewToolbar::new());
            toolbar.add_item(commit_view_toolbar, window, cx);
            let agent_diff_toolbar = cx.new(AgentDiffToolbar::new);
            toolbar.add_item(agent_diff_toolbar, window, cx);
            let basedpyright_banner = cx.new(|cx| BasedPyrightBanner::new(workspace, cx));
            toolbar.add_item(basedpyright_banner, window, cx);
            let image_view_toolbar = cx.new(|_| image_viewer::ImageViewToolbarControls::new());
            toolbar.add_item(image_view_toolbar, window, cx);
        })
    });
}

struct PendingAboutWindow;

impl gpui::Global for PendingAboutWindow {}

fn open_about_window(cx: &mut App) {
    fn about_window_icon(release_channel: ReleaseChannel) -> Arc<Image> {
        let bytes = match release_channel {
            ReleaseChannel::Dev => include_bytes!("../resources/app-icon-dev.png").as_slice(),
            ReleaseChannel::Nightly => {
                include_bytes!("../resources/app-icon-nightly.png").as_slice()
            }
            ReleaseChannel::Preview => {
                include_bytes!("../resources/app-icon-preview.png").as_slice()
            }
            ReleaseChannel::Stable => include_bytes!("../resources/app-icon.png").as_slice(),
        };

        Arc::new(Image::from_bytes(ImageFormat::Png, bytes.to_vec()))
    }

    struct AboutWindow {
        focus_handle: FocusHandle,
        ok_entry: NavigableEntry,
        copy_entry: NavigableEntry,
        app_icon: Arc<Image>,
        message: SharedString,
        commit: Option<SharedString>,
        full_version: SharedString,
    }

    impl AboutWindow {
        fn new(cx: &mut Context<Self>) -> Self {
            let release_channel = ReleaseChannel::global(cx);
            let release_channel_name = release_channel.display_name();
            let full_version: SharedString = AppVersion::global(cx).to_string().into();
            let version = env!("CARGO_PKG_VERSION");

            let debug = if cfg!(debug_assertions) {
                "(debug)"
            } else {
                ""
            };
            let message: SharedString = format!("{release_channel_name} {version} {debug}").into();
            let commit = AppCommitSha::try_global(cx)
                .map(|sha| sha.full())
                .filter(|commit| !commit.is_empty())
                .map(SharedString::from);

            Self {
                focus_handle: cx.focus_handle(),
                ok_entry: NavigableEntry::focusable(cx),
                copy_entry: NavigableEntry::focusable(cx),
                app_icon: about_window_icon(release_channel),
                message,
                commit,
                full_version,
            }
        }

        fn copy_details(&self, window: &mut Window, cx: &mut Context<Self>) {
            let content = match self.commit.as_ref() {
                Some(commit) => {
                    format!(
                        "{}\nCommit: {}\nVersion: {}",
                        self.message, commit, self.full_version
                    )
                }
                None => format!("{}\nVersion: {}", self.message, self.full_version),
            };
            cx.write_to_clipboard(ClipboardItem::new_string(content));
            window.remove_window();
        }
    }

    impl Render for AboutWindow {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let ok_is_focused = self.ok_entry.focus_handle.contains_focused(window, cx);
            let copy_is_focused = self.copy_entry.focus_handle.contains_focused(window, cx);

            Navigable::new(
                v_flex()
                    .id("about-window")
                    .track_focus(&self.focus_handle)
                    .on_action(cx.listener(|_, _: &menu::Cancel, window, _cx| {
                        window.remove_window();
                    }))
                    .min_w_0()
                    .size_full()
                    .bg(cx.theme().colors().editor_background)
                    .text_color(cx.theme().colors().text)
                    .p_4()
                    .when(cfg!(target_os = "macos"), |this| this.pt_10())
                    .gap_4()
                    .text_center()
                    .justify_between()
                    .child(
                        v_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(img(self.app_icon.clone()).size_16().flex_none())
                            .child(Headline::new(self.message.clone()))
                            .when_some(self.commit.clone(), |this, commit| {
                                this.child(
                                    Label::new("Commit")
                                        .color(Color::Muted)
                                        .size(LabelSize::XSmall),
                                )
                                .child(Label::new(commit).size(LabelSize::Small))
                            })
                            .child(
                                Label::new("Version")
                                    .color(Color::Muted)
                                    .size(LabelSize::XSmall),
                            )
                            .child(Label::new(self.full_version.clone()).size(LabelSize::Small)),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .track_focus(&self.ok_entry.focus_handle)
                                    .on_action(cx.listener(|_, _: &menu::Confirm, window, _cx| {
                                        window.remove_window();
                                    }))
                                    .child(
                                        Button::new("ok", "OK")
                                            .full_width()
                                            .style(ButtonStyle::OutlinedGhost)
                                            .toggle_state(ok_is_focused)
                                            .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                                            .on_click(cx.listener(|_, _, window, _cx| {
                                                window.remove_window();
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .track_focus(&self.copy_entry.focus_handle)
                                    .on_action(cx.listener(
                                        |this, _: &menu::Confirm, window, cx| {
                                            this.copy_details(window, cx);
                                        },
                                    ))
                                    .child(
                                        Button::new("copy", "Copy")
                                            .full_width()
                                            .style(ButtonStyle::Tinted(TintColor::Accent))
                                            .toggle_state(copy_is_focused)
                                            .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                                            .on_click(cx.listener(|this, _event, window, cx| {
                                                this.copy_details(window, cx);
                                            })),
                                    ),
                            ),
                    )
                    .into_any_element(),
            )
            .entry(self.ok_entry.clone())
            .entry(self.copy_entry.clone())
        }
    }

    impl Focusable for AboutWindow {
        fn focus_handle(&self, _cx: &App) -> FocusHandle {
            self.ok_entry.focus_handle.clone()
        }
    }

    // Don't open about window twice
    if let Some(existing) = cx
        .windows()
        .into_iter()
        .find_map(|w| w.downcast::<AboutWindow>())
    {
        existing
            .update(cx, |about_window, window, cx| {
                window.activate_window();
                about_window.ok_entry.focus_handle.focus(window, cx);
            })
            .log_err();
        return;
    }
    if cx.has_global::<PendingAboutWindow>() {
        return;
    }
    cx.set_global(PendingAboutWindow);

    let window_size = Size {
        width: px(440.),
        height: px(300.),
    };
    let display_id = cx.active_display().map(|display| display.id());

    let open_window = cx.open_window(
        WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some("About Zed".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(12.), px(12.))),
            }),
            window_bounds: Some(WindowBounds::centered(display_id, window_size, cx)),
            display_id,
            is_resizable: false,
            is_minimizable: false,
            kind: WindowKind::Floating,
            app_id: Some(ReleaseChannel::global(cx).app_id().to_owned()),
            ..Default::default()
        },
        |window, cx| {
            let about_window = cx.new(AboutWindow::new);
            let focus_handle = about_window.read(cx).ok_entry.focus_handle.clone();
            window.activate_window();
            focus_handle.focus(window, cx);
            about_window
        },
    );
    cx.spawn(async move |cx| {
        let result = open_window.await;
        cx.update(|cx| {
            cx.remove_global::<PendingAboutWindow>();
        });
        result.map(|_| ())
    })
    .detach_and_log_err(cx);
}

#[cfg(not(target_os = "windows"))]
fn install_cli(
    _: &mut Workspace,
    _: &install_cli::InstallCliBinary,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    install_cli::install_cli_binary(window, cx)
}

static WAITING_QUIT_CONFIRMATION: AtomicBool = AtomicBool::new(false);
fn quit(_: &Quit, cx: &mut App) {
    if WAITING_QUIT_CONFIRMATION.load(atomic::Ordering::Acquire) {
        return;
    }

    let should_confirm = WorkspaceSettings::get_global(cx).confirm_quit;
    cx.spawn(async move |cx| {
        let mut workspace_windows: Vec<WindowHandle<MultiWorkspace>> = cx.update(|cx| {
            cx.windows()
                .into_iter()
                .filter_map(|window| window.downcast::<MultiWorkspace>())
                .collect::<Vec<_>>()
        });

        // If multiple windows have unsaved changes, and need a save prompt,
        // prompt in the active window before switching to a different window.
        cx.update(|cx| {
            workspace_windows.sort_by_key(|window| window.is_active(cx) == Some(false));
        });

        if should_confirm && let Some(multi_workspace) = workspace_windows.first() {
            let answer = multi_workspace
                .update(cx, |_, window, cx| {
                    window.prompt(
                        PromptLevel::Info,
                        "Are you sure you want to quit?",
                        None,
                        &["Quit", "Cancel"],
                        cx,
                    )
                })
                .log_err();

            if let Some(answer) = answer {
                WAITING_QUIT_CONFIRMATION.store(true, atomic::Ordering::Release);
                let answer = answer.await.ok();
                WAITING_QUIT_CONFIRMATION.store(false, atomic::Ordering::Release);
                if answer != Some(0) {
                    return Ok(());
                }
            }
        }

        if !workspace::prepare_windows_to_quit(&workspace_windows, cx).await {
            return Ok(());
        }

        cx.update(|cx| cx.quit());
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

fn open_log_file(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    const MAX_LINES: usize = 1000;
    let app_state = workspace.app_state();
    let languages = app_state.languages.clone();
    let fs = app_state.fs.clone();
    cx.spawn_in(window, async move |workspace, cx| {
        let log = {
            let result = futures::join!(
                fs.load(&paths::old_log_file()),
                fs.load(&paths::log_file()),
                languages.language_for_name("log")
            );
            match result {
                (Err(_), Err(e), _) => Err(e),
                (old_log, new_log, lang) => {
                    let mut lines = VecDeque::with_capacity(MAX_LINES);
                    for line in old_log
                        .iter()
                        .flat_map(|log| log.lines())
                        .chain(new_log.iter().flat_map(|log| log.lines()))
                    {
                        if lines.len() == MAX_LINES {
                            lines.pop_front();
                        }
                        lines.push_back(line);
                    }
                    Ok((
                        lines
                            .into_iter()
                            .flat_map(|line| [line, "\n"])
                            .collect::<String>(),
                        lang.ok(),
                    ))
                }
            }
        };

        let (log, log_language) = match log {
            Ok((log, log_language)) => (log, log_language),
            Err(e) => {
                struct OpenLogError;

                workspace
                    .update(cx, |workspace, cx| {
                        workspace.show_notification(
                            NotificationId::unique::<OpenLogError>(),
                            cx,
                            |cx| {
                                cx.new(|cx| {
                                    MessageNotification::new(
                                        format!(
                                            "Unable to access/open log file at path \
                                                    {}: {e:#}",
                                            paths::log_file().display()
                                        ),
                                        cx,
                                    )
                                })
                            },
                        );
                    })
                    .ok();
                return;
            }
        };
        maybe!(async move {
            let project = workspace
                .read_with(cx, |workspace, _| workspace.project().clone())
                .ok()?;
            let buffer = project
                .update(cx, |project, cx| {
                    project.create_buffer(log_language, false, cx)
                })
                .await
                .ok()?;
            buffer.update(cx, |buffer, cx| {
                buffer.set_capability(Capability::ReadOnly, cx);
                buffer.set_text(log, cx);
            });

            let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx).with_title("Log".into()));

            let editor = cx
                .new_window_entity(|window, cx| {
                    let mut editor = Editor::for_multibuffer(buffer, Some(project), window, cx);
                    editor.set_read_only(true);
                    editor.set_breadcrumb_header(format!(
                        "Last {} lines in {}",
                        MAX_LINES,
                        paths::log_file().display()
                    ));
                    let last_multi_buffer_offset = editor.buffer().read(cx).len(cx);
                    editor.change_selections(Default::default(), window, cx, |s| {
                        s.select_ranges(Some(last_multi_buffer_offset..last_multi_buffer_offset));
                    });
                    editor
                })
                .ok()?;

            workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
                })
                .ok()
        })
        .await;
    })
    .detach();
}

fn notify_settings_errors(result: settings::SettingsParseResult, is_user: bool, cx: &mut App) {
    if let settings::ParseStatus::Failed { error: err } = &result.parse_status {
        let settings_type = if is_user { "user" } else { "global" };
        log::error!("Failed to load {} settings: {err}", settings_type);
    }

    let error = match result.parse_status {
        settings::ParseStatus::Failed { error } => Some(anyhow::format_err!(error)),
        settings::ParseStatus::Success => None,
        settings::ParseStatus::Unchanged => return,
    };
    let id = NotificationId::Named(format!("failed-to-parse-settings-{is_user}").into());

    let showed_parse_error = match error {
        Some(error) => {
            if let Some(InvalidSettingsError::LocalSettings { .. }) =
                error.downcast_ref::<InvalidSettingsError>()
            {
                false
                // Local settings errors are displayed by the projects
            } else {
                show_app_notification(id, cx, move |cx| {
                    cx.new(|cx| {
                        MessageNotification::new(format!("Invalid user settings file\n{error}"), cx)
                            .primary_message("Open Settings File")
                            .primary_icon(IconName::Settings)
                            .primary_on_click(|window, cx| {
                                window.dispatch_action(
                                    zed_actions::OpenSettingsFile.boxed_clone(),
                                    cx,
                                );
                                cx.emit(DismissEvent);
                            })
                    })
                });
                true
            }
        }
        None => {
            dismiss_app_notification(&id, cx);
            false
        }
    };
    let id = NotificationId::Named(format!("failed-to-migrate-settings-{is_user}").into());

    match result.migration_status {
        settings::MigrationStatus::Succeeded | settings::MigrationStatus::NotNeeded => {
            dismiss_app_notification(&id, cx);
        }
        settings::MigrationStatus::Failed { error: err } => {
            if !showed_parse_error {
                show_app_notification(id, cx, move |cx| {
                    cx.new(|cx| {
                        MessageNotification::new(
                            format!(
                                "Failed to migrate settings\n\
                                {err}"
                            ),
                            cx,
                        )
                        .primary_message("Open Settings File")
                        .primary_icon(IconName::Settings)
                        .primary_on_click(|window, cx| {
                            window.dispatch_action(zed_actions::OpenSettingsFile.boxed_clone(), cx);
                            cx.emit(DismissEvent);
                        })
                    })
                });
            }
        }
    };
}

fn init_global_config_error_notifications(cx: &mut App) {
    cx.observe_new(|_: &mut SettingsObserver, _, cx| {
        cx.subscribe_self::<SettingsObserverEvent>(|_, event, cx| {
            let (result, file_kind, on_click): (_, _, fn(&mut Window, &mut App)) = match event {
                SettingsObserverEvent::GlobalTasksUpdated(result) => {
                    (result, "tasks", |window, cx| {
                        window.dispatch_action(OpenTasks.boxed_clone(), cx)
                    })
                }
                SettingsObserverEvent::GlobalDebugScenariosUpdated(result) => {
                    (result, "debug scenarios", |window, cx| {
                        window.dispatch_action(OpenDebugTasks.boxed_clone(), cx)
                    })
                }
                _ => return,
            };
            let id = NotificationId::Named(format!("invalid-global-{file_kind}-file").into());
            match result {
                Ok(_) => dismiss_app_notification(&id, cx),
                Err(error) => {
                    let message = format!("Invalid global {file_kind} file\n{error}");
                    show_app_notification(id, cx, move |cx| {
                        cx.new(|cx| {
                            MessageNotification::new(message.clone(), cx)
                                .primary_message("Open File")
                                .primary_icon(IconName::Settings)
                                .primary_on_click(move |window, cx| {
                                    on_click(window, cx);
                                    cx.emit(DismissEvent);
                                })
                        })
                    });
                }
            }
        })
        .detach();
    })
    .detach();
}

#[derive(Copy, Clone, Debug, settings::RegisterSetting)]
struct CursorHideModeSetting(gpui::CursorHideMode);

impl Settings for CursorHideModeSetting {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self(match content.hide_mouse.unwrap_or_default() {
            settings::HideMouseMode::Never => gpui::CursorHideMode::Never,
            settings::HideMouseMode::OnTyping => gpui::CursorHideMode::OnTyping,
            settings::HideMouseMode::OnTypingAndAction => gpui::CursorHideMode::OnTypingAndAction,
        })
    }
}

fn init_cursor_hide_mode(cx: &mut App) {
    let apply = |cx: &mut App| cx.set_cursor_hide_mode(CursorHideModeSetting::get_global(cx).0);
    apply(cx);
    cx.observe_global::<SettingsStore>(apply).detach();
}

fn init_app_appearance(cx: &mut App) {
    // Force the native window chrome (border + titlebar) to match the selected theme.
    // `System` follows the OS (no override); any other theme forces its appearance, so a
    // dark theme doesn't render a light window border when the system is in light mode.
    let apply = |cx: &mut App| {
        let appearance = match ThemeSettings::get_global(cx).theme.mode() {
            Some(theme_settings::ThemeAppearanceMode::System) => None,
            _ => Some(match cx.theme().appearance() {
                theme::Appearance::Light => gpui::WindowAppearance::Light,
                theme::Appearance::Dark => gpui::WindowAppearance::Dark,
            }),
        };
        cx.set_window_appearance(appearance);
    };
    apply(cx);
    cx.observe_global::<SettingsStore>(apply).detach();
}

#[derive(Copy, Clone, Debug, settings::RegisterSetting)]
struct ReduceMotionSetting(settings::ReduceMotionMode);

impl Settings for ReduceMotionSetting {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self(content.reduce_motion.unwrap_or_default())
    }
}

fn init_reduce_motion(cx: &mut App) {
    let apply = |cx: &mut App| {
        let reduce_motion = ReduceMotionSetting::get_global(cx).0 == settings::ReduceMotionMode::On;
        cx.set_reduce_motion(reduce_motion);
    };
    apply(cx);
    cx.observe_global::<SettingsStore>(apply).detach();
}

/// Starts watching `~/.config/zed/AGENTS.md` (or the platform equivalent) and
/// surfaces any read errors using the same notification UI as settings errors.
///
/// The file itself is loaded into [`agent_settings::UserAgentsMd`] for inclusion
/// in prompts.
pub fn watch_user_agents_md(fs: Arc<dyn fs::Fs>, cx: &mut App) {
    struct UserAgentsMdParseError;
    let notification_id = NotificationId::unique::<UserAgentsMdParseError>();

    init_user_agents_md(fs, cx, move |state, cx| match state {
        UserAgentsMdState::Loaded(_) | UserAgentsMdState::Empty => {
            dismiss_app_notification(&notification_id, cx);
        }
        UserAgentsMdState::Error(message) => {
            let path = paths::agents_file().display().to_string();
            log::error!("Failed to load user AGENTS.md from {path}: {message}");
            let body = format!("Failed to load {path}\n{message}");
            let notification_id = notification_id.clone();
            show_app_notification(notification_id, cx, move |cx| {
                let body = body.clone();
                cx.new(|cx| MessageNotification::new(body, cx))
            });
        }
    });
}

pub fn watch_settings_files(fs: Arc<dyn fs::Fs>, cx: &mut App) {
    MigrationNotification::set_global(cx.new(|_| MigrationNotification), cx);

    SettingsStore::update_global(cx, move |store, cx| {
        store.watch_settings_files(fs, cx, |settings_file, result, cx| {
            let is_user = matches!(settings_file, SettingsFile::User);
            let migrating_in_memory =
                matches!(&result.migration_status, MigrationStatus::Succeeded);
            notify_settings_errors(result, is_user, cx);
            if let Some(notifier) = MigrationNotification::try_global(cx) {
                notifier.update(cx, |_, cx| {
                    cx.emit(MigrationEvent::ContentChanged {
                        migration_type: MigrationType::Settings,
                        migrating_in_memory,
                    });
                });
            }
        });
    });
}

pub fn handle_keymap_file_changes(
    mut user_keymap_file_rx: mpsc::UnboundedReceiver<String>,
    user_keymap_watcher: gpui::Task<()>,
    cx: &mut App,
) {
    let (base_keymap_tx, mut base_keymap_rx) = mpsc::unbounded();
    let (keyboard_layout_tx, mut keyboard_layout_rx) = mpsc::unbounded();
    let mut old_base_keymap = *BaseKeymap::get_global(cx);
    let mut old_vim_enabled = VimModeSetting::get_global(cx).0;
    let mut old_helix_enabled = vim_mode_setting::HelixModeSetting::get_global(cx).0;
    let mut old_disable_ai = DisableAiSettings::get_global(cx).disable_ai;

    cx.observe_global::<SettingsStore>(move |cx| {
        let new_base_keymap = *BaseKeymap::get_global(cx);
        let new_vim_enabled = VimModeSetting::get_global(cx).0;
        let new_helix_enabled = vim_mode_setting::HelixModeSetting::get_global(cx).0;
        let new_disable_ai = DisableAiSettings::get_global(cx).disable_ai;

        if new_disable_ai != old_disable_ai {
            reload_menus(cx);
        }

        if new_base_keymap != old_base_keymap
            || new_vim_enabled != old_vim_enabled
            || new_helix_enabled != old_helix_enabled
            || new_disable_ai != old_disable_ai
        {
            old_base_keymap = new_base_keymap;
            old_vim_enabled = new_vim_enabled;
            old_helix_enabled = new_helix_enabled;
            old_disable_ai = new_disable_ai;

            base_keymap_tx.unbounded_send(()).unwrap();
        }
    })
    .detach();

    #[cfg(target_os = "windows")]
    {
        let mut current_layout_id = cx.keyboard_layout().id().to_string();
        cx.on_keyboard_layout_change(move |cx| {
            let next_layout_id = cx.keyboard_layout().id();
            if next_layout_id != current_layout_id {
                current_layout_id = next_layout_id.to_string();
                keyboard_layout_tx.unbounded_send(()).ok();
            }
        })
        .detach();
    }

    #[cfg(not(target_os = "windows"))]
    {
        let mut current_mapping = cx.keyboard_mapper().get_key_equivalents().cloned();
        cx.on_keyboard_layout_change(move |cx| {
            let next_mapping = cx.keyboard_mapper().get_key_equivalents();
            if current_mapping.as_ref() != next_mapping {
                current_mapping = next_mapping.cloned();
                keyboard_layout_tx.unbounded_send(()).ok();
            }
        })
        .detach();
    }

    load_default_keymap(cx);

    struct KeymapParseErrorNotification;
    let notification_id = NotificationId::unique::<KeymapParseErrorNotification>();

    cx.spawn(async move |cx| {
        let _user_keymap_watcher = user_keymap_watcher;
        let mut user_keymap_content = String::new();
        let mut migrating_in_memory = false;
        loop {
            select_biased! {
                _ = base_keymap_rx.next() => {},
                _ = keyboard_layout_rx.next() => {},
                content = user_keymap_file_rx.next() => {
                    if let Some(content) = content {
                        if let Ok(Some(migrated_content)) = migrate_keymap(&content) {
                            user_keymap_content = migrated_content;
                            migrating_in_memory = true;
                        } else {
                            user_keymap_content = content;
                            migrating_in_memory = false;
                        }
                    }
                }
            };
            cx.update(|cx| {
                if let Some(notifier) = MigrationNotification::try_global(cx) {
                    notifier.update(cx, |_, cx| {
                        cx.emit(MigrationEvent::ContentChanged {
                            migration_type: MigrationType::Keymap,
                            migrating_in_memory,
                        });
                    });
                }
                let load_result = KeymapFile::load(&user_keymap_content, cx);
                match load_result {
                    KeymapFileLoadResult::Success { key_bindings } => {
                        reload_keymaps(cx, key_bindings);
                        dismiss_app_notification(&notification_id, cx);
                    }
                    KeymapFileLoadResult::SomeFailedToLoad {
                        key_bindings,
                        error_message,
                    } => {
                        if !key_bindings.is_empty() {
                            reload_keymaps(cx, key_bindings);
                        }
                        show_keymap_file_load_error(notification_id.clone(), error_message, cx);
                    }
                    KeymapFileLoadResult::JsonParseFailure { error } => {
                        show_keymap_file_json_error(notification_id.clone(), &error, cx)
                    }
                }
            });
        }
    })
    .detach();
}

fn show_keymap_file_json_error(
    notification_id: NotificationId,
    error: &anyhow::Error,
    cx: &mut App,
) {
    let message: SharedString =
        format!("JSON parse error in keymap file. Bindings not reloaded.\n\n{error}").into();
    show_app_notification(notification_id, cx, move |cx| {
        cx.new(|cx| {
            MessageNotification::new(message.clone(), cx)
                .primary_message("Open Keymap File")
                .primary_icon(IconName::Settings)
                .primary_on_click(|window, cx| {
                    window.dispatch_action(zed_actions::OpenKeymapFile.boxed_clone(), cx);
                    cx.emit(DismissEvent);
                })
        })
    });
}

fn show_keymap_file_load_error(
    notification_id: NotificationId,
    error_message: MarkdownString,
    cx: &mut App,
) {
    show_markdown_app_notification(
        notification_id,
        error_message,
        "Open Keymap File".into(),
        |window, cx| {
            window.dispatch_action(zed_actions::OpenKeymapFile.boxed_clone(), cx);
            cx.emit(DismissEvent);
        },
        cx,
    )
}

fn show_markdown_app_notification<F>(
    notification_id: NotificationId,
    message: MarkdownString,
    primary_button_message: SharedString,
    primary_button_on_click: F,
    cx: &mut App,
) where
    F: 'static + Send + Sync + Fn(&mut Window, &mut Context<MessageNotification>),
{
    let markdown = cx.new(|cx| Markdown::new(message.0.into(), None, None, cx));
    let primary_button_on_click = Arc::new(primary_button_on_click);

    show_app_notification(notification_id, cx, move |cx| {
        let markdown = markdown.clone();
        let primary_button_message = primary_button_message.clone();
        let primary_button_on_click = primary_button_on_click.clone();

        cx.new(move |cx| {
            MessageNotification::new_from_builder(cx, move |window, cx| {
                image_cache(retain_all("notification-cache"))
                    .child(div().text_ui(cx).child(MarkdownElement::new(
                        markdown.clone(),
                        MarkdownStyle::themed(MarkdownFont::Editor, window, cx),
                    )))
                    .into_any()
            })
            .primary_message(primary_button_message)
            .primary_icon(IconName::Settings)
            .primary_on_click_arc(primary_button_on_click)
        })
    })
}

fn reload_menus(cx: &mut App) {
    let menus = app_menus(cx);
    cx.set_menus(menus);
}

fn reload_keymaps(cx: &mut App, mut user_key_bindings: Vec<KeyBinding>) {
    cx.clear_key_bindings();
    load_default_keymap(cx);

    for key_binding in &mut user_key_bindings {
        key_binding.set_meta(KeybindSource::User.meta());
    }
    cx.bind_keys(filter_disabled_ai_bindings(user_key_bindings, cx));
    reload_menus(cx);
    // On Windows, this is set in the `update_jump_list` method of the `HistoryManager`.
    #[cfg(not(target_os = "windows"))]
    cx.set_dock_menu(vec![gpui::MenuItem::action(
        "New Window",
        workspace::NewWindow,
    )]);
    // todo: nicer api here?
    keymap_editor::KeymapEventChannel::trigger_keymap_changed(cx);
}

pub fn load_default_keymap(cx: &mut App) {
    let base_keymap = *BaseKeymap::get_global(cx);
    if base_keymap == BaseKeymap::None {
        return;
    }

    cx.bind_keys(filter_disabled_ai_bindings(
        KeymapFile::load_asset(DEFAULT_KEYMAP_PATH, Some(KeybindSource::Default), cx).unwrap(),
        cx,
    ));

    if let Some(asset_path) = base_keymap.asset_path() {
        cx.bind_keys(filter_disabled_ai_bindings(
            KeymapFile::load_asset(asset_path, Some(KeybindSource::Base), cx).unwrap(),
            cx,
        ));
    }

    if VimModeSetting::get_global(cx).0 || vim_mode_setting::HelixModeSetting::get_global(cx).0 {
        cx.bind_keys(filter_disabled_ai_bindings(
            KeymapFile::load_asset(VIM_KEYMAP_PATH, Some(KeybindSource::Vim), cx).unwrap(),
            cx,
        ));
    }

    cx.bind_keys(
        KeymapFile::load_asset(
            SPECIFIC_OVERRIDES_KEYMAP_PATH,
            Some(KeybindSource::Default),
            cx,
        )
        .unwrap(),
    );
}

/// Namespaces of actions that are part of an AI feature. When the user opts out
/// of AI via the `disable_ai` setting, bindings to these actions are dropped so
/// that lower-precedence editor defaults (e.g. `editor::NewlineBelow` for
/// `ctrl-enter`) can fire instead of being shadowed by an action whose handler
/// silently no-ops.
const AI_ACTION_NAMESPACES: &[&str] = &[
    "acp::",
    "agent::",
    "assistant::",
    "edit_prediction::",
    "inline_assistant::",
    "zeta::",
];

fn is_ai_keybinding(binding: &KeyBinding) -> bool {
    let name = binding.action().name();
    AI_ACTION_NAMESPACES
        .iter()
        .any(|namespace| name.starts_with(namespace))
}

fn filter_disabled_ai_bindings(bindings: Vec<KeyBinding>, cx: &App) -> Vec<KeyBinding> {
    if !DisableAiSettings::get_global(cx).disable_ai {
        return bindings;
    }
    bindings
        .into_iter()
        .filter(|binding| !is_ai_keybinding(binding))
        .collect()
}

/// Populates a freshly opened window according to the `on_new_window` setting.
///
/// For `EmptyTab` this opens an empty buffer. For `Launchpad` the window is left
/// without any items so the pane falls back to displaying the Launchpad.
fn initialize_new_window(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if WorkspaceSettings::get_global(cx).on_new_window != settings::OnNewWindow::EmptyTab {
        return;
    }
    // Create buffer synchronously to avoid flicker
    let project = workspace.project().clone();
    let buffer = project.update(cx, |project, cx| {
        project.create_local_buffer("", None, true, cx)
    });
    buffer.update(cx, |buffer, _| {
        buffer.set_content_language_detection_enabled(true);
    });
    let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project), window, cx));
    workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
}

pub fn open_new_ssh_project_from_project(
    workspace: &mut Workspace,
    paths: Vec<PathBuf>,
    create_new_window: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<anyhow::Result<()>> {
    let app_state = workspace.app_state().clone();
    let Some(ssh_client) = workspace.project().read(cx).remote_client() else {
        return Task::ready(Err(anyhow::anyhow!("Not an ssh project")));
    };
    let connection_options = ssh_client.read(cx).connection_options().clone();
    let requesting_window = if create_new_window {
        None
    } else {
        window.window_handle().downcast::<MultiWorkspace>()
    };
    cx.spawn_in(window, async move |_, cx| {
        open_remote_project(
            connection_options,
            paths,
            app_state,
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                requesting_window,
                ..Default::default()
            },
            cx,
        )
        .await
        .map(|_| ())
    })
}

fn open_project_settings_file(
    workspace: &mut Workspace,
    _: &OpenProjectSettingsFile,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if let Some(task) = open_local_file(
        workspace,
        local_settings_file_relative_path(),
        initial_project_settings_content(),
        window,
        cx,
    ) {
        task.detach_and_log_err(cx);
    }
}

fn open_project_tasks_file(
    workspace: &mut Workspace,
    _: &OpenProjectTasks,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if let Some(task) = open_local_file(
        workspace,
        local_tasks_file_relative_path(),
        initial_tasks_content(),
        window,
        cx,
    ) {
        task.detach_and_log_err(cx);
    }
}

fn open_worktree_setup_tasks_file(
    workspace: &mut Workspace,
    _: &zed_actions::OpenWorktreeSetupTasks,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    // Kept harmless on purpose: tasks with the `create_worktree` hook run automatically
    // when a worktree is created, so the example must be safe to save unedited.
    const WORKTREE_SETUP_TASK_EXAMPLE: &str = r#"  {
    // Runs automatically after Zed creates a new git worktree.
    // $ZED_WORKTREE_ROOT is the new worktree's root directory, and
    // $ZED_MAIN_GIT_WORKTREE is the original repository's working directory.
    "label": "Set up new worktree",
    "command": "echo \"Setting up $ZED_WORKTREE_ROOT — edit this command\"",
    "cwd": "$ZED_WORKTREE_ROOT",
    "hooks": ["create_worktree"]
  }"#;

    let Some(open_task) = open_local_file(
        workspace,
        local_tasks_file_relative_path(),
        settings::initial_worktree_setup_tasks_content(),
        window,
        cx,
    ) else {
        return;
    };

    cx.spawn_in(window, async move |_, cx| {
        let editor = open_task.await?;
        editor.update_in(cx, |editor, window, cx| {
            // Skip insertion if the file already mentions the hook (even in a comment,
            // like the seeded template's example — uncommenting it beats duplicating it).
            // `create_git_worktree` is a serde alias for the same hook.
            let text = editor.text(cx);
            if text.contains("create_worktree") || text.contains("create_git_worktree") {
                return anyhow::Ok(());
            }
            tasks_ui::insert_task_json_into_editor(
                editor,
                WORKTREE_SETUP_TASK_EXAMPLE.to_string(),
                window,
                cx,
            )
        })?
    })
    .detach_and_log_err(cx);
}

fn open_project_debug_tasks_file(
    workspace: &mut Workspace,
    _: &zed_actions::OpenProjectDebugTasks,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if let Some(task) = open_local_file(
        workspace,
        local_debug_file_relative_path(),
        initial_local_debug_tasks_content(),
        window,
        cx,
    ) {
        task.detach_and_log_err(cx);
    }
}

fn open_local_file(
    workspace: &mut Workspace,
    settings_relative_path: &'static RelPath,
    initial_contents: Cow<'static, str>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Option<gpui::Task<anyhow::Result<Entity<Editor>>>> {
    let project = workspace.project().clone();
    let worktree = project
        .read(cx)
        .visible_worktrees(cx)
        .find_map(|tree| tree.read(cx).root_entry()?.is_dir().then_some(tree));
    if let Some(worktree) = worktree {
        let tree_id = worktree.read(cx).id();
        Some(cx.spawn_in(window, async move |workspace, cx| {
            // Check if the file actually exists on disk (even if it's excluded from worktree)
            let file_exists = {
                let full_path = worktree.read_with(cx, |tree, _| {
                    tree.abs_path().join(settings_relative_path.as_std_path())
                });

                let fs = project.read_with(cx, |project, _| project.fs().clone());

                fs.metadata(&full_path)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|metadata| !metadata.is_dir && !metadata.is_fifo)
            };

            if !file_exists {
                if let Some(dir_path) = settings_relative_path.parent()
                    && worktree.read_with(cx, |tree, _| tree.entry_for_path(dir_path).is_none())
                {
                    project
                        .update(cx, |project, cx| {
                            project.create_entry((tree_id, dir_path), true, cx)
                        })
                        .await
                        .context("worktree was removed")?;
                }

                if worktree.read_with(cx, |tree, _| {
                    tree.entry_for_path(settings_relative_path).is_none()
                }) {
                    project
                        .update(cx, |project, cx| {
                            project.create_entry((tree_id, settings_relative_path), false, cx)
                        })
                        .await
                        .context("worktree was removed")?;
                }
            }

            let editor = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_path((tree_id, settings_relative_path), None, true, window, cx)
                })?
                .await?
                .downcast::<Editor>()
                .context("unexpected item type: expected editor item")?;

            editor.update(cx, |editor, cx| {
                if let Some(buffer) = editor.buffer().read(cx).as_singleton()
                    && buffer.read(cx).is_empty()
                {
                    buffer.update(cx, |buffer, cx| {
                        buffer.edit([(0..0, initial_contents)], None, cx)
                    });
                }
            });

            anyhow::Ok(editor)
        }))
    } else {
        struct NoOpenFolders;

        workspace.show_notification(NotificationId::unique::<NoOpenFolders>(), cx, |cx| {
            cx.new(|cx| MessageNotification::new("This project has no folders open.", cx))
        });
        None
    }
}

fn open_bundled_file(
    workspace: &mut Workspace,
    text: Cow<'static, str>,
    title: &'static str,
    language: &'static str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let existing = workspace.items_of_type::<Editor>(cx).find(|editor| {
        editor.read_with(cx, |editor, cx| {
            editor.read_only(cx)
                && editor.title(cx).as_ref() == title
                && editor
                    .buffer()
                    .read(cx)
                    .as_singleton()
                    .is_some_and(|buffer| buffer.read(cx).file().is_none())
        })
    });
    if let Some(existing) = existing {
        workspace.activate_item(&existing, true, true, window, cx);
        return;
    }

    let language = workspace.app_state().languages.language_for_name(language);
    cx.spawn_in(window, async move |workspace, cx| {
        let language = language.await.log_err();
        workspace
            .update_in(cx, move |workspace, window, cx| {
                let project = workspace.project().clone();
                let buffer = project.update(cx, move |project, cx| {
                    project.create_buffer(language, false, cx)
                });
                cx.spawn_in(window, async move |workspace, cx| {
                    let buffer = buffer.await?;
                    buffer.update(cx, |buffer, cx| {
                        buffer.set_text(text.into_owned(), cx);
                        buffer.set_capability(Capability::ReadOnly, cx);
                    });
                    let buffer =
                        cx.new(|cx| MultiBuffer::singleton(buffer, cx).with_title(title.into()));
                    workspace.update_in(cx, |workspace, window, cx| {
                        workspace.add_item_to_active_pane(
                            Box::new(cx.new(|cx| {
                                let mut editor = Editor::for_multibuffer(
                                    buffer,
                                    Some(project.clone()),
                                    window,
                                    cx,
                                );
                                editor.set_read_only(true);
                                editor.set_should_serialize(false, cx);
                                editor.set_breadcrumb_header(title.into());
                                editor
                            })),
                            None,
                            true,
                            window,
                            cx,
                        )
                    })
                })
            })?
            .await
    })
    .detach_and_log_err(cx);
}

fn open_settings_file(
    abs_path: &'static Path,
    default_content: impl FnOnce() -> Rope + Send + 'static,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    cx.spawn_in(window, async move |workspace, cx| {
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.with_local_or_wsl_workspace(window, cx, move |workspace, window, cx| {
                    let project = workspace.project().clone();

                    cx.spawn_in(window, async move |workspace, cx| {
                        let config_dir = project
                            .update(cx, |project, cx| {
                                project.try_windows_path_to_wsl(paths::config_dir().as_path(), cx)
                            })
                            .await?;
                        // Set up a dedicated worktree for settings, since
                        // otherwise we're dropping and re-starting LSP servers
                        // for each file inside on every settings file
                        // close/open

                        // TODO: Do note that all other external files (e.g.
                        // drag and drop from OS) still have their worktrees
                        // released on file close, causing LSP servers'
                        // restarts.
                        let (_worktree, _) = project
                            .update(cx, |project, cx| {
                                project.find_or_create_worktree(&config_dir, false, cx)
                            })
                            .await?;

                        workspace
                            .update_in(cx, |_, window, cx| {
                                create_and_open_local_file(abs_path, window, cx, default_content)
                            })?
                            .await?;
                        anyhow::Ok(())
                    })
                })
            })?
            .await?
            .await?;
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

/// Eagerly loads the active theme and icon theme based on the selections in the
/// theme settings.
///
/// This fast path exists to load these themes as soon as possible so the user
/// doesn't see the default themes while waiting on extensions to load.
pub(crate) fn eager_load_active_theme_and_icon_theme(fs: Arc<dyn Fs>, cx: &mut App) {
    let extension_store = ExtensionStore::global(cx);
    let theme_registry = ThemeRegistry::global(cx);
    let theme_settings = ThemeSettings::get_global(cx);
    let appearance = SystemAppearance::global(cx).0;

    enum LoadTarget {
        Theme(PathBuf),
        IconTheme((PathBuf, PathBuf)),
    }

    let theme_name = theme_settings.theme.name(appearance);
    let icon_theme_name = theme_settings.icon_theme.name(appearance);
    let themes_to_load = [
        theme_registry
            .get(&theme_name.0)
            .is_err()
            .then(|| {
                extension_store
                    .read(cx)
                    .path_to_extension_theme(&theme_name.0)
            })
            .flatten()
            .map(LoadTarget::Theme),
        theme_registry
            .get_icon_theme(&icon_theme_name.0)
            .is_err()
            .then(|| {
                extension_store
                    .read(cx)
                    .path_to_extension_icon_theme(&icon_theme_name.0)
            })
            .flatten()
            .map(LoadTarget::IconTheme),
    ];

    enum ReloadTarget {
        Theme,
        IconTheme,
    }

    let executor = cx.background_executor();
    let reload_tasks = parking_lot::Mutex::new(Vec::with_capacity(themes_to_load.len()));

    let mut themes_to_load = themes_to_load.into_iter().flatten().peekable();

    if themes_to_load.peek().is_none() {
        return;
    }

    cx.foreground_executor().block_on(executor.scoped(|scope| {
        for load_target in themes_to_load {
            let theme_registry = &theme_registry;
            let reload_tasks = &reload_tasks;
            let fs = fs.clone();

            scope.spawn(async move {
                match load_target {
                    LoadTarget::Theme(theme_path) => {
                        if let Some(bytes) = fs
                            .load_bytes(&theme_path)
                            .await
                            .with_context(|| format!("loading theme bytes from {theme_path:?}"))
                            .log_err()
                            && load_user_theme(theme_registry, &bytes).log_err().is_some()
                        {
                            reload_tasks.lock().push(ReloadTarget::Theme);
                        }
                    }
                    LoadTarget::IconTheme((icon_theme_path, icons_root_path)) => {
                        if let Some(bytes) = fs
                            .load_bytes(&icon_theme_path)
                            .await
                            .with_context(|| format!("loading icon bytes from {icon_theme_path:?}"))
                            .log_err()
                            && theme_registry
                                .load_icon_theme(&icon_theme_path, &icons_root_path, bytes)
                                .log_err()
                                .is_some()
                        {
                            reload_tasks.lock().push(ReloadTarget::IconTheme);
                        }
                    }
                }
            });
        }
    }));

    for reload_target in reload_tasks.into_inner() {
        match reload_target {
            ReloadTarget::Theme => theme_settings::reload_theme(cx),
            ReloadTarget::IconTheme => theme_settings::reload_icon_theme(cx),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assets::Assets;
    use collections::HashSet;
    use editor::{
        DisplayPoint, Editor, MultiBufferOffset, SelectionEffects, display_map::DisplayRow,
    };
    use extension::ExtensionHostProxy;
    use fs::FakeFs;
    use gpui::{
        Action, AnyWindowHandle, App, AssetSource, BorrowAppContext, Modifiers, OwnedMenuItem,
        TestAppContext, UpdateGlobal, VisualTestContext, WindowHandle, actions, point, px,
    };
    use http_client::BlockedHttpClient;
    use language::LanguageRegistry;
    use languages::{markdown_lang, rust_lang};
    use pretty_assertions::{assert_eq, assert_ne};
    use project::{Project, ProjectPath};
    use prompt_store::PromptBuilder;
    use remote::RemoteClient;
    use remote_server::{HeadlessAppState, HeadlessProject};
    use semver::Version;
    use serde_json::json;
    use settings::{SaturatingBool, SettingsStore, SplicingVec, watch_config_file};
    use std::{
        cell::{Cell, RefCell},
        path::{Path, PathBuf},
        rc::Rc,
        sync::Arc,
        time::Duration,
    };
    use theme::ThemeRegistry;
    use util::{
        path,
        rel_path::{RelPath, rel_path},
    };
    use workspace::MultiWorkspace;
    use workspace::{
        NewFile, OpenOptions, OpenPathPromptResult, OpenVisible, SERIALIZATION_THROTTLE_TIME,
        SaveIntent, SplitDirection, WorkspaceHandle,
        item::SaveOptions,
        item::{Item, ItemHandle},
        open_new, open_paths, pane,
    };

    async fn flush_workspace_serialization(
        window: &WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) {
        let all_tasks = window
            .update(cx, |multi_workspace, window, cx| {
                let mut tasks = multi_workspace
                    .workspaces()
                    .map(|workspace| {
                        workspace.update(cx, |workspace, cx| {
                            workspace.flush_serialization(window, cx)
                        })
                    })
                    .collect::<Vec<_>>();
                tasks.push(multi_workspace.flush_serialization(cx));
                tasks
            })
            .unwrap();

        futures::future::join_all(all_tasks).await;
    }

    #[gpui::test]
    async fn test_partial_file_index_status_bar_message(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        set_file_scan_depth(cx, 1);

        let fs = app_state.fs.as_fake();
        fs.insert_tree(
            path!("/root"),
            json!({
                "junk": {
                    "a": {
                        "b": {
                            "deep.txt": ""
                        }
                    }
                },
                "top.txt": ""
            }),
        )
        .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let indicator = workspace.update_in(cx, |workspace, window, cx| {
            activity_indicator::ActivityIndicator::new(workspace, window, cx)
        });
        cx.run_until_parked();

        indicator.update(cx, |indicator, cx| {
            assert_eq!(
                indicator.message_to_render(cx),
                Some("Partial file index".to_string())
            );
        });

        set_file_scan_depth(cx, 0);
        cx.run_until_parked();

        indicator.update(cx, |indicator, cx| {
            assert_eq!(indicator.message_to_render(cx), None);
        });

        set_file_scan_depth(cx, 1);
        cx.run_until_parked();

        indicator.update(cx, |indicator, cx| {
            assert_eq!(
                indicator.message_to_render(cx),
                Some("Partial file index".to_string())
            );
        });

        cx.executor().advance_clock(
            activity_indicator::DEFERRED_SCAN_MESSAGE_TIMEOUT + Duration::from_secs(1),
        );
        cx.run_until_parked();

        indicator.update(cx, |indicator, cx| {
            assert_eq!(indicator.message_to_render(cx), None);
        });

        fs.insert_tree(
            path!("/root/other"),
            json!({
                "x": {
                    "y": ""
                }
            }),
        )
        .await;
        cx.run_until_parked();

        indicator.update(cx, |indicator, cx| {
            assert_eq!(indicator.message_to_render(cx), None);
        });
    }

    #[gpui::test]
    async fn test_open_non_existing_file(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    "a": {
                    },
                }),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/a/new"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.read(|cx| cx.windows().len()), 1);

        let multi_workspace = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    assert!(workspace.active_item_as::<Editor>(cx).is_some())
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_open_remote_from_existing_connection_reuses_window(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();

        server_cx.update(|cx| {
            release_channel::init(Version::new(0, 0, 0), cx);
        });

        let (connection_options, server_session, connect_guard) =
            RemoteClient::fake_server(cx, server_cx);
        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/"),
                json!({
                    "project": {},
                    "other-project": {},
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let languages = Arc::new(LanguageRegistry::new(server_cx.executor()));
        let extension_host_proxy = Arc::new(ExtensionHostProxy::new());
        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs,
                    http_client,
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
                    languages,
                    extension_host_proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });
        drop(connect_guard);

        let mut async_cx = cx.to_async();
        open_remote_project(
            connection_options,
            vec![PathBuf::from(path!("/project"))],
            app_state,
            OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("opening the initial remote project should succeed");
        executor.run_until_parked();

        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        window
            .update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let remote_client = workspace
                        .project()
                        .read(cx)
                        .remote_client()
                        .expect("initial project should have a remote client");
                    remote_client.update(cx, |remote_client, cx| {
                        remote_client.force_server_not_running(cx);
                    });
                });
            })
            .unwrap();
        executor.run_until_parked();

        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, _cx| {
                    workspace.set_prompt_for_open_path(Box::new(|_, _, mode, _, _| {
                        let (sender, receiver) = futures::channel::oneshot::channel();
                        sender
                            .send(Some(OpenPathPromptResult {
                                paths: vec![PathBuf::from(path!("/other-project"))],
                                open_in_new_window: mode == OpenPathPromptMode::NewWindow,
                            }))
                            .expect("path prompt receiver should be open");
                        receiver
                    }));
                });
                window.dispatch_action(
                    Box::new(zed_actions::OpenRemote {
                        from_existing_connection: true,
                        create_new_window: Some(false),
                    }),
                    cx,
                );
            })
            .unwrap();
        executor.run_until_parked();

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "create_new_window: false should reuse the current window"
        );
        cx.simulate_prompt_answer("Cancel");
        executor.run_until_parked();
    }

    #[gpui::test]
    async fn test_open_from_no_windows(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/root"), json!({ "file.txt": "" }))
            .await;
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.use_system_path_prompts = Some(true);
                settings.workspace.default_open_behavior = Some(DefaultOpenBehavior::NewWindow);
            });
        });
        assert_eq!(cx.windows().len(), 0);
        cx.update(|cx| cx.dispatch_action(&workspace::Open::default()));
        cx.run_until_parked();
        cx.simulate_path_prompt_response(|_| Some(vec![PathBuf::from(path!("/root/file.txt"))]));
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 1);
        cx.windows()[0]
            .downcast::<MultiWorkspace>()
            .unwrap()
            .update(cx, |multi_workspace, _, cx| {
                assert_eq!(
                    multi_workspace.workspace().read(cx).open_item_abs_paths(cx),
                    vec![PathBuf::from(path!("/root/file.txt"))]
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_open_paths_action(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    "a": {
                        "aa": null,
                        "ab": null,
                    },
                    "b": {
                        "ba": null,
                        "bb": null,
                    },
                    "c": {
                        "ca": null,
                        "cb": null,
                    },
                    "d": {
                        "da": null,
                        "db": null,
                    },
                    "e": {
                        "ea": null,
                        "eb": null,
                    }
                }),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[
                    PathBuf::from(path!("/root/a")),
                    PathBuf::from(path!("/root/b")),
                ],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.read(|cx| cx.windows().len()), 1);

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/a"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.read(|cx| cx.windows().len()), 1);
        let multi_workspace_1 = cx
            .read(|cx| cx.windows()[0].downcast::<MultiWorkspace>())
            .unwrap();
        cx.run_until_parked();
        multi_workspace_1
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    assert_eq!(workspace.worktrees(cx).count(), 2);
                    assert!(workspace.right_dock().read(cx).is_open());
                    assert!(
                        workspace
                            .active_pane()
                            .read(cx)
                            .focus_handle(cx)
                            .is_focused(window)
                    );
                });
            })
            .unwrap();

        cx.update(|cx| {
            open_paths(
                &[
                    PathBuf::from(path!("/root/c")),
                    PathBuf::from(path!("/root/d")),
                ],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.read(|cx| cx.windows().len()), 1);
        cx.run_until_parked();
        multi_workspace_1
            .update(cx, |multi_workspace, _window, cx| {
                assert_eq!(multi_workspace.workspaces().count(), 2);
                assert!(multi_workspace.sidebar_open());
                let workspace = multi_workspace.workspace().read(cx);
                assert_eq!(
                    workspace
                        .worktrees(cx)
                        .map(|w| w.read(cx).abs_path())
                        .collect::<Vec<_>>(),
                    &[
                        Path::new(path!("/root/c")).into(),
                        Path::new(path!("/root/d")).into(),
                    ]
                );
            })
            .unwrap();

        // Opening with -n (reuse_worktrees: false) still creates a new window.
        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/e"))],
                app_state,
                workspace::OpenOptions {
                    workspace_matching: workspace::WorkspaceMatching::None,
                    ..Default::default()
                },
                cx,
            )
        })
        .await
        .unwrap();
        cx.background_executor.run_until_parked();
        assert_eq!(cx.read(|cx| cx.windows().len()), 2);
    }

    #[gpui::test]
    async fn test_open_add_new(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({"a": "hey", "b": "", "dir": {"c": "f"}}),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/dir"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/a"))],
                app_state.clone(),
                workspace::OpenOptions {
                    workspace_matching: workspace::WorkspaceMatching::MatchSubdirectory,
                    ..Default::default()
                },
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        // Opening a file inside the existing worktree with -n creates a new window.
        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/dir/c"))],
                app_state.clone(),
                workspace::OpenOptions {
                    workspace_matching: workspace::WorkspaceMatching::None,
                    ..Default::default()
                },
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.update(|cx| cx.windows().len()), 2);

        // Opening a path NOT in any existing worktree with -n creates a new window.
        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/b"))],
                app_state.clone(),
                workspace::OpenOptions {
                    workspace_matching: workspace::WorkspaceMatching::None,
                    ..Default::default()
                },
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.update(|cx| cx.windows().len()), 3);
    }

    #[gpui::test]
    async fn test_open_file_in_many_spaces(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({"dir1": {"a": "b"}, "dir2": {"c": "d"}}),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/dir1/a"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/dir2/c"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        // Opening a directory with default options adds to the existing window
        // rather than creating a new one.
        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/dir2"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        // Opening a directory already in a worktree with -n creates a new window.
        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/dir2"))],
                app_state.clone(),
                workspace::OpenOptions {
                    workspace_matching: workspace::WorkspaceMatching::None,
                    ..Default::default()
                },
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.update(|cx| cx.windows().len()), 2);

        // Opening a directory NOT in any worktree with -n creates a new window.
        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root"))],
                app_state.clone(),
                workspace::OpenOptions {
                    workspace_matching: workspace::WorkspaceMatching::None,
                    ..Default::default()
                },
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.update(|cx| cx.windows().len()), 3);
    }

    #[gpui::test]
    async fn test_window_edit_state_restoring_disabled(cx: &mut TestAppContext) {
        let executor = cx.executor();
        let app_state = init_test(cx);

        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .session
                        .get_or_insert_default()
                        .restore_unsaved_buffers = Some(false)
                });
            });
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/root"), json!({"a": "hey"}))
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/a"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        // When opening the workspace, the window is not in a edited state.
        let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        let window_is_edited = |window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext| {
            cx.update(|cx| window.read(cx).unwrap().workspace().read(cx).is_edited())
        };
        let pane = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace().read(cx).active_pane().clone()
            })
            .unwrap();
        let editor = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_item(cx)
                    .unwrap()
                    .downcast::<Editor>()
                    .unwrap()
            })
            .unwrap();

        assert!(!window_is_edited(window, cx));

        // Editing a buffer marks the window as edited.
        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| editor.insert("EDIT", window, cx));
            })
            .unwrap();

        assert!(window_is_edited(window, cx));

        // Undoing the edit restores the window's edited state.
        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| {
                    editor.undo(&Default::default(), window, cx)
                });
            })
            .unwrap();
        assert!(!window_is_edited(window, cx));

        // Redoing the edit marks the window as edited again.
        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| {
                    editor.redo(&Default::default(), window, cx)
                });
            })
            .unwrap();
        assert!(window_is_edited(window, cx));
        let weak = editor.downgrade();

        // Closing the item restores the window's edited state.
        let close = window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    drop(editor);
                    pane.close_active_item(&Default::default(), window, cx)
                })
            })
            .unwrap();
        executor.run_until_parked();

        cx.simulate_prompt_answer("Don't Save");
        close.await.unwrap();

        // Advance the clock to ensure that the item has been serialized and dropped from the queue
        cx.executor().advance_clock(Duration::from_secs(1));

        weak.assert_released();
        assert!(!window_is_edited(window, cx));
        // Opening the buffer again doesn't impact the window's edited state.
        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/a"))],
                app_state,
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        executor.run_until_parked();

        window
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let editor = workspace
                        .active_item(cx)
                        .unwrap()
                        .downcast::<Editor>()
                        .unwrap();

                    editor.update(cx, |editor, cx| {
                        assert_eq!(editor.text(cx), "hey");
                    });
                });
            })
            .unwrap();

        let editor = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_item(cx)
                    .unwrap()
                    .downcast::<Editor>()
                    .unwrap()
            })
            .unwrap();
        assert!(!window_is_edited(window, cx));

        // Editing the buffer marks the window as edited.
        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| editor.insert("EDIT", window, cx));
            })
            .unwrap();
        executor.run_until_parked();
        assert!(window_is_edited(window, cx));

        // Ensure closing the window via the mouse gets preempted due to the
        // buffer having unsaved changes.
        assert!(!VisualTestContext::from_window(window.into(), cx).simulate_close());
        executor.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        // The window is successfully closed after the user dismisses the prompt.
        cx.simulate_prompt_answer("Don't Save");
        executor.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 0);
    }

    #[ignore = "This test has timing issues across platforms."]
    #[gpui::test]
    async fn test_window_edit_state_restoring_enabled(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/root"), json!({"a": "hey"}))
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/a"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        // When opening the workspace, the window is not in a edited state.
        let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        let window_is_edited = |window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext| {
            cx.update(|cx| window.read(cx).unwrap().workspace().read(cx).is_edited())
        };
        let workspace_database_id = |window: WindowHandle<MultiWorkspace>,
                                     cx: &mut TestAppContext| {
            cx.update(|cx| window.read(cx).unwrap().workspace().read(cx).database_id())
        };

        let editor = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_item(cx)
                    .unwrap()
                    .downcast::<Editor>()
                    .unwrap()
            })
            .unwrap();

        assert!(!window_is_edited(window, cx));
        let initial_database_id = workspace_database_id(window, cx);
        assert!(
            initial_database_id.is_some(),
            "a restored workspace must have a stable database id"
        );

        // Editing a buffer marks the window as edited.
        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| editor.insert("EDIT", window, cx));
            })
            .unwrap();
        cx.run_until_parked();

        assert!(window_is_edited(window, cx));

        // Advance the clock to make sure the workspace is serialized
        cx.executor().advance_clock(Duration::from_secs(1));

        // When closing the window, no prompt shows up and the window is closed.
        // buffer having unsaved changes.
        assert!(!VisualTestContext::from_window(window.into(), cx).simulate_close());
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 0);

        // When we now reopen the window, the edited state and the edited buffer are back
        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/root/a"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        assert!(cx.update(|cx| cx.active_window().is_some()));

        cx.run_until_parked();

        // When opening the workspace, the window is not in a edited state.
        let window = cx.update(|cx| {
            cx.active_window()
                .unwrap()
                .downcast::<MultiWorkspace>()
                .unwrap()
        });
        assert!(window_is_edited(window, cx));
        assert_eq!(
            workspace_database_id(window, cx),
            initial_database_id,
            "the workspace must keep the same database id across a close/reopen cycle"
        );

        window
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let editor = workspace
                        .active_item(cx)
                        .unwrap()
                        .downcast::<editor::Editor>()
                        .unwrap();
                    editor.update(cx, |editor, cx| {
                        assert_eq!(editor.text(cx), "EDIThey");
                        assert!(editor.is_dirty(cx));
                    });
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_new_empty_workspace(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        cx.update(|cx| {
            open_new(
                Default::default(),
                app_state.clone(),
                cx,
                |workspace, window, cx| {
                    Editor::new_file(workspace, &Default::default(), window, cx)
                },
            )
        })
        .await
        .unwrap();
        cx.run_until_parked();

        let multi_workspace = cx
            .update(|cx| cx.windows().first().unwrap().downcast::<MultiWorkspace>())
            .unwrap();

        let editor = multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let editor = workspace
                        .active_item(cx)
                        .unwrap()
                        .downcast::<editor::Editor>()
                        .unwrap();
                    editor.update(cx, |editor, cx| {
                        assert!(editor.text(cx).is_empty());
                        assert!(!editor.is_dirty(cx));
                    });

                    editor
                })
            })
            .unwrap();

        let save_task = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.save_active_item(SaveIntent::Save, window, cx)
                })
            })
            .unwrap();
        app_state.fs.create_dir(Path::new("/root")).await.unwrap();
        cx.background_executor.run_until_parked();
        cx.simulate_new_path_selection(|_| Some(PathBuf::from("/root/the-new-name")));
        save_task.await.unwrap();
        multi_workspace
            .update(cx, |_, _, cx| {
                editor.update(cx, |editor, cx| {
                    assert!(!editor.is_dirty(cx));
                    assert_eq!(editor.title(cx), "the-new-name");
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_new_window_initial_items(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        for on_new_window in [
            settings::OnNewWindow::Launchpad,
            settings::OnNewWindow::Readme,
            settings::OnNewWindow::EmptyTab,
        ] {
            set_on_new_window(Some(on_new_window), cx);
            cx.update(|cx| {
                open_new(
                    OpenOptions::default(),
                    app_state.clone(),
                    cx,
                    initialize_new_window,
                )
            })
            .await
            .expect("open blank window");
            cx.run_until_parked();

            let window = cx
                .windows()
                .first()
                .expect("blank window")
                .downcast::<MultiWorkspace>()
                .expect("workspace window");
            window
                .update(cx, |multi_workspace, window, cx| {
                    let workspace = multi_workspace.workspace().read(cx);
                    let expected_items =
                        usize::from(on_new_window == settings::OnNewWindow::EmptyTab);
                    assert_eq!(workspace.items(cx).count(), expected_items);
                    assert_eq!(workspace.active_pane().read(cx).items_len(), expected_items);
                    if expected_items == 1 {
                        let editor = workspace
                            .active_item_as::<Editor>(cx)
                            .expect("empty editor");
                        assert_eq!(editor.read(cx).text(cx), "");
                    }
                    window.remove_window();
                })
                .expect("read blank window");
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn test_open_paths_readme_selection(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    "default": {"README.md": ""},
                    "empty_tab": {"README.md": ""},
                    "markdown": {"README": "", "README.txt": "", "readme.md": ""},
                    "extensionless": {"Readme": ""},
                    "fallback": {
                        "README.md": {"file.md": ""},
                        "Readme.txt": ""
                    },
                    "invalid": {
                        "README.md": {"file.md": ""},
                        "README": {},
                        "README-extra.md": "",
                        "readme.template.md": "",
                        "rEaDmE.Md": "",
                        "README.adoc": "",
                        "prefix-readme.md": "",
                        "docs": {"README.md": ""}
                    },
                    "first": {"README.txt": ""},
                    "second": {"README.md": ""},
                    "parent": {"README.md": "", "src": {"README.md": ""}},
                    "local_settings": {
                        "README.md": "",
                        ".zed": {
                            "settings.json": r#"{"on_new_window": "readme"}"#
                        }
                    },
                    "none": {"code.rs": ""},
                    "explicit": {"README.md": "", "code.rs": ""},
                    "missing": {"README.md": ""}
                }),
            )
            .await;

        let readme = Some(settings::OnNewWindow::Readme);
        for (on_new_window, paths, expected_path, preview) in [
            (None, vec!["default"], None, false),
            (
                Some(settings::OnNewWindow::EmptyTab),
                vec!["empty_tab"],
                None,
                false,
            ),
            (readme, vec!["markdown"], Some("markdown/readme.md"), true),
            (
                readme,
                vec!["extensionless"],
                Some("extensionless/Readme"),
                true,
            ),
            (readme, vec!["fallback"], Some("fallback/Readme.txt"), true),
            (readme, vec!["invalid"], None, false),
            (
                readme,
                vec!["none", "first", "second"],
                Some("first/README.txt"),
                true,
            ),
            (
                readme,
                vec!["parent", "parent/src"],
                Some("parent/README.md"),
                true,
            ),
            (None, vec!["local_settings"], None, false),
            (
                readme,
                vec!["explicit", "explicit/code.rs"],
                Some("explicit/code.rs"),
                false,
            ),
            (
                readme,
                vec!["missing/new.rs", "missing"],
                Some("missing/new.rs"),
                false,
            ),
        ] {
            set_on_new_window(on_new_window, cx);
            let paths = paths
                .iter()
                .map(|path| Path::new(path!("/root")).join(path))
                .collect::<Vec<_>>();
            let expected_paths = expected_path
                .into_iter()
                .map(|path| Path::new(path!("/root")).join(path))
                .collect::<Vec<_>>();
            let result = open_test_workspace_paths(paths, app_state.clone(), cx).await;
            assert_workspace_item_paths(&result.workspace, &expected_paths, cx);
            result.workspace.read_with(cx, |workspace, cx| {
                let pane = workspace.active_pane().read(cx);
                let expected_preview = if preview {
                    Some(pane.active_item().expect("README item").item_id())
                } else {
                    None
                };
                assert_eq!(pane.preview_item_id(), expected_preview);
            });
            result
                .window
                .update(cx, |_, window, _| window.remove_window())
                .expect("close workspace");
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn test_open_remote_project_readme(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        set_on_new_window(Some(settings::OnNewWindow::Readme), cx);
        server_cx.update(|cx| {
            release_channel::init(Version::new(0, 0, 0), cx);
            HeadlessProject::init(cx);
        });
        let remote_fs = FakeFs::new(server_cx.executor());
        for (name, explicit_file, expected_file) in [
            ("directory", None, Some("README.md")),
            ("explicit", Some("code.rs"), Some("code.rs")),
            ("failed", Some(path!("/missing-parent/code.rs")), None),
        ] {
            let root = Path::new(path!("/root")).join(name);
            remote_fs
                .insert_tree(&root, json!({"README.md": "", "code.rs": ""}))
                .await;
            let (connection_options, server_session, connect_guard) =
                RemoteClient::fake_server(cx, server_cx);
            let languages = Arc::new(LanguageRegistry::new(server_cx.executor()));
            let _headless = server_cx.new(|cx| {
                HeadlessProject::new(
                    HeadlessAppState {
                        session: server_session.clone(),
                        fs: remote_fs.clone(),
                        http_client: Arc::new(BlockedHttpClient),
                        managed_resources: HeadlessProject::create_managed_resources(
                            server_session,
                            cx,
                        ),
                        languages,
                        extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                        startup_time: std::time::Instant::now(),
                    },
                    false,
                    cx,
                )
            });
            drop(connect_guard);
            let mut paths = vec![root.clone()];
            if let Some(explicit_file) = explicit_file {
                paths.push(root.join(explicit_file));
            }
            let window = open_remote_project(
                connection_options,
                paths,
                app_state.clone(),
                OpenOptions {
                    workspace_matching: workspace::WorkspaceMatching::None,
                    ..OpenOptions::default()
                },
                &mut cx.to_async(),
            )
            .await
            .expect("open remote project");
            cx.run_until_parked();
            let workspace = window
                .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
                .expect("remote workspace");
            let expected_paths = expected_file
                .into_iter()
                .map(|path| root.join(path))
                .collect::<Vec<_>>();
            assert_workspace_item_paths(&workspace, &expected_paths, cx);
            window
                .update(cx, |_, window, _| window.remove_window())
                .expect("close remote workspace");
            drop(workspace);
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn test_open_paths_readme_after_restoration(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        for restore_item in [false, true] {
            set_on_new_window(Some(settings::OnNewWindow::Launchpad), cx);
            let root = Path::new(path!("/root")).join(format!("restore-{restore_item}"));
            app_state
                .fs
                .as_fake()
                .insert_tree(&root, json!({"README.md": "", "code.rs": ""}))
                .await;
            let mut paths = vec![root.clone()];
            if restore_item {
                paths.push(root.join("code.rs"));
            }
            let result = open_test_workspace_paths(paths, app_state.clone(), cx).await;
            let database_id = result
                .workspace
                .read_with(cx, |workspace, _| workspace.database_id())
                .expect("persisted workspace id");
            flush_workspace_serialization(&result.window, cx).await;
            result
                .window
                .update(cx, |_, window, _| window.remove_window())
                .expect("close workspace");
            drop(result);
            cx.run_until_parked();

            set_on_new_window(Some(settings::OnNewWindow::Readme), cx);
            let result = open_test_workspace_paths(vec![root.clone()], app_state.clone(), cx).await;
            assert_eq!(
                result
                    .workspace
                    .read_with(cx, |workspace, _| workspace.database_id()),
                Some(database_id)
            );
            let expected_path = root.join(if restore_item { "code.rs" } else { "README.md" });
            assert_workspace_item_paths(&result.workspace, &[expected_path], cx);
            result
                .window
                .update(cx, |_, window, _| window.remove_window())
                .expect("close workspace");
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn test_add_folder_does_not_open_readme(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        set_on_new_window(Some(settings::OnNewWindow::Readme), cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    "existing": {"code.rs": ""},
                    "added": {"README.md": ""}
                }),
            )
            .await;
        let root = Path::new(path!("/root"));
        let result =
            open_test_workspace_paths(vec![root.join("existing")], app_state.clone(), cx).await;
        assert_workspace_item_paths(&result.workspace, &[], cx);
        result
            .window
            .update(cx, |_, window, cx| {
                result.workspace.update(cx, |workspace, cx| {
                    workspace.open_paths(
                        vec![root.join("added")],
                        OpenOptions {
                            visible: Some(workspace::OpenVisible::All),
                            ..OpenOptions::default()
                        },
                        None,
                        window,
                        cx,
                    )
                })
            })
            .expect("add folder")
            .await;
        cx.run_until_parked();
        result.workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace
                    .root_paths(cx)
                    .iter()
                    .map(|path| path.to_path_buf())
                    .collect::<Vec<_>>(),
                vec![root.join("existing"), root.join("added")]
            );
        });
        assert_workspace_item_paths(&result.workspace, &[], cx);
    }

    #[gpui::test]
    async fn test_open_paths_readme_case_insensitive_fs(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        set_on_new_window(Some(settings::OnNewWindow::Readme), cx);
        let fs = app_state.fs.as_fake();
        fs.set_case_sensitive(false);
        fs.insert_tree(path!("/root"), json!({"readme.md": ""}))
            .await;
        let result =
            open_test_workspace_paths(vec![PathBuf::from(path!("/root"))], app_state.clone(), cx)
                .await;
        assert_workspace_item_paths(
            &result.workspace,
            &[PathBuf::from(path!("/root/readme.md"))],
            cx,
        );
    }

    #[gpui::test]
    async fn test_open_entry(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    "a": {
                        "file1": "contents 1",
                        "file2": "contents 2",
                        "file3": "contents 3",
                    },
                }),
            )
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        project.update(cx, |project, _cx| project.languages().add(markdown_lang()));
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let entries = cx.read(|cx| workspace.file_project_paths(cx));
        let file1 = entries[0].clone();
        let file2 = entries[1].clone();
        let file3 = entries[2].clone();

        // Open the first entry
        let entry_1 = window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |w, cx| {
                    w.open_path(file1.clone(), None, true, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap();
        cx.read(|cx| {
            let pane = workspace.read(cx).active_pane().read(cx);
            assert_eq!(
                pane.active_item().unwrap().project_path(cx),
                Some(file1.clone())
            );
            assert_eq!(pane.items_len(), 1);
        });

        // Open the second entry
        window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |w, cx| {
                    w.open_path(file2.clone(), None, true, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap();
        cx.read(|cx| {
            let pane = workspace.read(cx).active_pane().read(cx);
            assert_eq!(
                pane.active_item().unwrap().project_path(cx),
                Some(file2.clone())
            );
            assert_eq!(pane.items_len(), 2);
        });

        // Open the first entry again. The existing pane item is activated.
        let entry_1b = window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |w, cx| {
                    w.open_path(file1.clone(), None, true, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap();
        assert_eq!(entry_1.item_id(), entry_1b.item_id());

        cx.read(|cx| {
            let pane = workspace.read(cx).active_pane().read(cx);
            assert_eq!(
                pane.active_item().unwrap().project_path(cx),
                Some(file1.clone())
            );
            assert_eq!(pane.items_len(), 2);
        });

        // Split the pane with the first entry, then open the second entry again.
        window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |w, cx| {
                    w.split_and_clone(w.active_pane().clone(), SplitDirection::Right, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap();
        window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |w, cx| {
                    w.open_path(file2.clone(), None, true, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap();

        cx.read(|cx| {
            assert_eq!(
                workspace
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .active_item()
                    .unwrap()
                    .project_path(cx),
                Some(file2.clone())
            );
        });

        // Open the third entry twice concurrently. Only one pane item is added.
        let (t1, t2) = window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |w, cx| {
                    (
                        w.open_path(file3.clone(), None, true, window, cx),
                        w.open_path(file3.clone(), None, true, window, cx),
                    )
                })
            })
            .unwrap();
        t1.await.unwrap();
        t2.await.unwrap();
        cx.read(|cx| {
            let pane = workspace.read(cx).active_pane().read(cx);
            assert_eq!(
                pane.active_item().unwrap().project_path(cx),
                Some(file3.clone())
            );
            let pane_entries = pane
                .items()
                .map(|i| i.project_path(cx).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(pane_entries, &[file1, file2, file3]);
        });
    }

    #[gpui::test]
    async fn test_open_paths(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "dir1": {
                        "a.txt": ""
                    },
                    "dir2": {
                        "b.txt": ""
                    },
                    "dir3": {
                        "c.txt": ""
                    },
                    "d.txt": ""
                }),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/dir1/"))],
                app_state,
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        #[track_caller]
        fn assert_project_panel_selection(
            workspace: &Workspace,
            expected_worktree_path: &Path,
            expected_entry_path: &RelPath,
            cx: &App,
        ) {
            let project_panel = [
                workspace.left_dock().read(cx).panel::<ProjectPanel>(),
                workspace.right_dock().read(cx).panel::<ProjectPanel>(),
                workspace.bottom_dock().read(cx).panel::<ProjectPanel>(),
            ]
            .into_iter()
            .find_map(std::convert::identity)
            .expect("found no project panels")
            .read(cx);
            let (selected_worktree, selected_entry) = project_panel
                .selected_entry(cx)
                .expect("project panel should have a selected entry");
            assert_eq!(
                selected_worktree.abs_path().as_ref(),
                expected_worktree_path,
                "Unexpected project panel selected worktree path"
            );
            assert_eq!(
                selected_entry.path.as_ref(),
                expected_entry_path,
                "Unexpected project panel selected entry path"
            );
        }

        // Open a file within an existing worktree.
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_paths(
                        vec![path!("/dir1/a.txt").into()],
                        OpenOptions {
                            visible: Some(OpenVisible::All),
                            ..Default::default()
                        },
                        None,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await;
        cx.run_until_parked();
        cx.read(|cx| {
            let workspace = workspace.read(cx);
            assert_project_panel_selection(
                workspace,
                Path::new(path!("/dir1")),
                rel_path("a.txt"),
                cx,
            );
            assert_eq!(
                workspace
                    .active_pane()
                    .read(cx)
                    .active_item()
                    .unwrap()
                    .act_as::<Editor>(cx)
                    .unwrap()
                    .read(cx)
                    .title(cx),
                "a.txt"
            );
        });

        // Open a file outside of any existing worktree.
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_paths(
                        vec![path!("/dir2/b.txt").into()],
                        OpenOptions {
                            visible: Some(OpenVisible::All),
                            ..Default::default()
                        },
                        None,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await;
        cx.run_until_parked();
        cx.read(|cx| {
            let workspace = workspace.read(cx);
            assert_project_panel_selection(
                workspace,
                Path::new(path!("/dir2/b.txt")),
                rel_path(""),
                cx,
            );
            let worktree_roots = workspace
                .worktrees(cx)
                .map(|w| w.read(cx).as_local().unwrap().abs_path().as_ref())
                .collect::<HashSet<_>>();
            assert_eq!(
                worktree_roots,
                vec![path!("/dir1"), path!("/dir2/b.txt")]
                    .into_iter()
                    .map(Path::new)
                    .collect(),
            );
            assert_eq!(
                workspace
                    .active_pane()
                    .read(cx)
                    .active_item()
                    .unwrap()
                    .act_as::<Editor>(cx)
                    .unwrap()
                    .read(cx)
                    .title(cx),
                "b.txt"
            );
        });

        // Ensure opening a directory and one of its children only adds one worktree.
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_paths(
                        vec![path!("/dir3").into(), path!("/dir3/c.txt").into()],
                        OpenOptions {
                            visible: Some(OpenVisible::All),
                            ..Default::default()
                        },
                        None,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await;
        cx.run_until_parked();
        cx.read(|cx| {
            let workspace = workspace.read(cx);
            assert_project_panel_selection(
                workspace,
                Path::new(path!("/dir3")),
                rel_path("c.txt"),
                cx,
            );
            let worktree_roots = workspace
                .worktrees(cx)
                .map(|w| w.read(cx).as_local().unwrap().abs_path().as_ref())
                .collect::<HashSet<_>>();
            assert_eq!(
                worktree_roots,
                vec![path!("/dir1"), path!("/dir2/b.txt"), path!("/dir3")]
                    .into_iter()
                    .map(Path::new)
                    .collect(),
            );
            assert_eq!(
                workspace
                    .active_pane()
                    .read(cx)
                    .active_item()
                    .unwrap()
                    .act_as::<Editor>(cx)
                    .unwrap()
                    .read(cx)
                    .title(cx),
                "c.txt"
            );
        });

        // Ensure opening invisibly a file outside an existing worktree adds a new, invisible worktree.
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_paths(
                        vec![path!("/d.txt").into()],
                        OpenOptions {
                            visible: Some(OpenVisible::None),
                            ..Default::default()
                        },
                        None,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await;
        cx.run_until_parked();
        cx.read(|cx| {
            let workspace = workspace.read(cx);
            assert_project_panel_selection(workspace, Path::new(path!("/d.txt")), rel_path(""), cx);
            let worktree_roots = workspace
                .worktrees(cx)
                .map(|w| w.read(cx).as_local().unwrap().abs_path().as_ref())
                .collect::<HashSet<_>>();
            assert_eq!(
                worktree_roots,
                vec![
                    path!("/dir1"),
                    path!("/dir2/b.txt"),
                    path!("/dir3"),
                    path!("/d.txt")
                ]
                .into_iter()
                .map(Path::new)
                .collect(),
            );

            let visible_worktree_roots = workspace
                .visible_worktrees(cx)
                .map(|w| w.read(cx).as_local().unwrap().abs_path().as_ref())
                .collect::<HashSet<_>>();
            assert_eq!(
                visible_worktree_roots,
                vec![path!("/dir1"), path!("/dir2/b.txt"), path!("/dir3")]
                    .into_iter()
                    .map(Path::new)
                    .collect(),
            );

            assert_eq!(
                workspace
                    .active_pane()
                    .read(cx)
                    .active_item()
                    .unwrap()
                    .act_as::<Editor>(cx)
                    .unwrap()
                    .read(cx)
                    .title(cx),
                "d.txt"
            );
        });
    }

    #[gpui::test]
    async fn test_opening_excluded_paths(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |project_settings| {
                    project_settings.project.worktree.file_scan_exclusions =
                        Some(SplicingVec::from(vec![
                            "excluded_dir".to_string(),
                            "**/.git".to_string(),
                        ]));
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    ".gitignore": "ignored_dir\n",
                    ".git": {
                        "HEAD": "ref: refs/heads/main",
                    },
                    "regular_dir": {
                        "file": "regular file contents",
                    },
                    "ignored_dir": {
                        "ignored_subdir": {
                            "file": "ignored subfile contents",
                        },
                        "file": "ignored file contents",
                    },
                    "excluded_dir": {
                        "file": "excluded file contents",
                        "ignored_subdir": {
                            "file": "ignored subfile contents",
                        },
                    },
                }),
            )
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        project.update(cx, |project, _cx| project.languages().add(markdown_lang()));
        let window = cx.add_window({
            let project = project.clone();
            |window, cx| MultiWorkspace::test_new(project, window, cx)
        });
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let initial_entries = cx.read(|cx| workspace.file_project_paths(cx));
        let paths_to_open = [
            PathBuf::from(path!("/root/excluded_dir/file")),
            PathBuf::from(path!("/root/.git/HEAD")),
            PathBuf::from(path!("/root/excluded_dir/ignored_subdir")),
        ];
        let workspace::OpenResult {
            window: opened_workspace,
            opened_items: new_items,
            ..
        } = cx
            .update(|cx| {
                workspace::open_paths(
                    &paths_to_open,
                    app_state,
                    workspace::OpenOptions::default(),
                    cx,
                )
            })
            .await
            .unwrap();

        assert_eq!(
            opened_workspace
                .read_with(cx, |mw, _| mw.workspace().entity_id())
                .unwrap(),
            workspace.entity_id(),
            "Excluded files in subfolders of a workspace root should be opened in the workspace"
        );
        let mut opened_paths = cx.read(|cx| {
            assert_eq!(
                new_items.len(),
                paths_to_open.len(),
                "Expect to get the same number of opened items as submitted paths to open"
            );
            new_items
                .iter()
                .zip(paths_to_open.iter())
                .map(|(i, path)| {
                    match i {
                        Some(Ok(i)) => Some(i.project_path(cx).map(|p| p.path)),
                        Some(Err(e)) => panic!("Excluded file {path:?} failed to open: {e:?}"),
                        None => None,
                    }
                    .flatten()
                })
                .collect::<Vec<_>>()
        });
        opened_paths.sort();
        assert_eq!(
            opened_paths,
            vec![
                None,
                Some(rel_path(".git/HEAD").into()),
                Some(rel_path("excluded_dir/file").into()),
            ],
            "Excluded files should get opened, excluded dir should not get opened"
        );

        let entries = cx.read(|cx| workspace.file_project_paths(cx));
        assert_eq!(
            initial_entries, entries,
            "Workspace entries should not change after opening excluded files and directories paths"
        );

        cx.read(|cx| {
                let pane = workspace.read(cx).active_pane().read(cx);
                let mut opened_buffer_paths = pane
                    .items()
                    .map(|i| {
                        i.project_path(cx)
                            .expect("all excluded files that got open should have a path")
                            .path
                    })
                    .collect::<Vec<_>>();
                opened_buffer_paths.sort();
                assert_eq!(
                    opened_buffer_paths,
                    vec![rel_path(".git/HEAD").into(), rel_path("excluded_dir/file").into()],
                    "Despite not being present in the worktrees, buffers for excluded files are opened and added to the pane"
                );
            });
    }

    #[gpui::test]
    async fn test_save_conflicting_item(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/root"), json!({ "a.txt": "" }))
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        project.update(cx, |project, _cx| project.languages().add(markdown_lang()));
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        // Open a file within an existing worktree.
        window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.open_paths(
                        vec![PathBuf::from(path!("/root/a.txt"))],
                        OpenOptions {
                            visible: Some(OpenVisible::All),
                            ..Default::default()
                        },
                        None,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await;
        let editor = cx.read(|cx| {
            let pane = workspace.read(cx).active_pane().read(cx);
            let item = pane.active_item().unwrap();
            item.downcast::<Editor>().unwrap()
        });

        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| editor.handle_input("x", window, cx));
            })
            .unwrap();

        app_state
            .fs
            .as_fake()
            .insert_file(path!("/root/a.txt"), b"changed".to_vec())
            .await;

        cx.run_until_parked();
        cx.read(|cx| assert!(editor.is_dirty(cx)));
        cx.read(|cx| assert!(editor.has_conflict(cx)));

        let save_task = window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.save_active_item(SaveIntent::Save, window, cx)
                })
            })
            .unwrap();
        cx.background_executor.run_until_parked();
        cx.simulate_prompt_answer("Overwrite");
        save_task.await.unwrap();
        window
            .update(cx, |_, _, cx| {
                editor.update(cx, |editor, cx| {
                    assert!(!editor.is_dirty(cx));
                    assert!(!editor.has_conflict(cx));
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_open_and_save_new_file(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .create_dir(Path::new(path!("/root")))
            .await
            .unwrap();

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        project.update(cx, |project, _| {
            project.languages().add(markdown_lang());
            project.languages().add(rust_lang());
        });
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let worktree = cx.read(|cx| workspace.read(cx).worktrees(cx).next().unwrap());

        // Create a new untitled buffer
        cx.dispatch_action(window.into(), NewFile);
        let editor = cx.read(|cx| {
            workspace
                .read(cx)
                .active_item(cx)
                .unwrap()
                .downcast::<Editor>()
                .unwrap()
        });

        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| {
                    assert!(!editor.is_dirty(cx));
                    assert_eq!(editor.title(cx), "untitled");
                    assert!(Arc::ptr_eq(
                        &editor
                            .buffer()
                            .read(cx)
                            .language_at(MultiBufferOffset(0), cx)
                            .unwrap(),
                        &languages::PLAIN_TEXT
                    ));
                    editor.handle_input("hi", window, cx);
                    assert!(editor.is_dirty(cx));
                });
            })
            .unwrap();

        // Save the buffer. This prompts for a filename.
        let save_task = window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.save_active_item(SaveIntent::Save, window, cx)
                })
            })
            .unwrap();
        cx.background_executor.run_until_parked();
        cx.simulate_new_path_selection(|parent_dir| {
            assert_eq!(parent_dir, Path::new(path!("/root")));
            Some(parent_dir.join("the-new-name.rs"))
        });
        cx.read(|cx| {
            assert!(editor.is_dirty(cx));
            assert_eq!(editor.read(cx).title(cx), "hi");
        });

        // When the save completes, the buffer's title is updated and the language is assigned based
        // on the path.
        save_task.await.unwrap();
        window
            .update(cx, |_, _, cx| {
                editor.update(cx, |editor, cx| {
                    assert!(!editor.is_dirty(cx));
                    assert_eq!(editor.title(cx), "the-new-name.rs");
                    assert_eq!(
                        editor
                            .buffer()
                            .read(cx)
                            .language_at(MultiBufferOffset(0), cx)
                            .unwrap()
                            .name(),
                        "Rust"
                    );
                });
            })
            .unwrap();

        // Edit the file and save it again. This time, there is no filename prompt.
        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| {
                    editor.handle_input(" there", window, cx);
                    assert!(editor.is_dirty(cx));
                });
            })
            .unwrap();

        let save_task = window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.save_active_item(SaveIntent::Save, window, cx)
                })
            })
            .unwrap();
        save_task.await.unwrap();

        assert!(!cx.did_prompt_for_new_path());
        window
            .update(cx, |_, _, cx| {
                editor.update(cx, |editor, cx| {
                    assert!(!editor.is_dirty(cx));
                    assert_eq!(editor.title(cx), "the-new-name.rs")
                });
            })
            .unwrap();

        // Open the same newly-created file in another pane item. The new editor should reuse
        // the same buffer.
        cx.dispatch_action(window.into(), NewFile);
        window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.split_and_clone(
                        workspace.active_pane().clone(),
                        SplitDirection::Right,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();
        window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.open_path(
                        (worktree.read(cx).id(), rel_path("the-new-name.rs")),
                        None,
                        true,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();
        let editor2 = cx.read(|cx| {
            workspace
                .read(cx)
                .active_item(cx)
                .unwrap()
                .downcast::<Editor>()
                .unwrap()
        });
        cx.read(|cx| {
            assert_eq!(
                editor2.read(cx).buffer().read(cx).as_singleton().unwrap(),
                editor.read(cx).buffer().read(cx).as_singleton().unwrap()
            );
        })
    }

    #[gpui::test]
    async fn test_setting_language_when_saving_as_single_file_worktree(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state.fs.create_dir(Path::new("/root")).await.unwrap();

        let project = Project::test(app_state.fs.clone(), [], cx).await;
        project.update(cx, |project, _| {
            project.languages().add(language::rust_lang());
            project.languages().add(language::markdown_lang());
        });
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        // Create a new untitled buffer
        cx.dispatch_action(window.into(), NewFile);
        let editor = cx.read(|cx| {
            workspace
                .read(cx)
                .active_item(cx)
                .unwrap()
                .downcast::<Editor>()
                .unwrap()
        });
        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| {
                    assert!(Arc::ptr_eq(
                        &editor
                            .buffer()
                            .read(cx)
                            .language_at(MultiBufferOffset(0), cx)
                            .unwrap(),
                        &languages::PLAIN_TEXT
                    ));
                    editor.handle_input("hi", window, cx);
                    assert!(editor.is_dirty(cx));
                });
            })
            .unwrap();

        // Save the buffer. This prompts for a filename.
        let save_task = window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.save_active_item(SaveIntent::Save, window, cx)
                })
            })
            .unwrap();
        cx.background_executor.run_until_parked();
        cx.simulate_new_path_selection(|_| Some(PathBuf::from("/root/the-new-name.rs")));
        save_task.await.unwrap();
        // The buffer is not dirty anymore and the language is assigned based on the path.
        window
            .update(cx, |_, _, cx| {
                editor.update(cx, |editor, cx| {
                    assert!(!editor.is_dirty(cx));
                    assert_eq!(
                        editor
                            .buffer()
                            .read(cx)
                            .language_at(MultiBufferOffset(0), cx)
                            .unwrap()
                            .name(),
                        "Rust"
                    )
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_pane_actions(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    "a": {
                        "file1": "contents 1",
                        "file2": "contents 2",
                        "file3": "contents 3",
                    },
                }),
            )
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        project.update(cx, |project, _cx| project.languages().add(markdown_lang()));
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(*window, cx);

        let entries = cx.read(|cx| workspace.file_project_paths(cx));
        let file1 = entries[0].clone();

        let pane_1 = cx.read(|cx| workspace.read(cx).active_pane().clone());

        workspace
            .update_in(cx, |w, window, cx| {
                w.open_path(file1.clone(), None, true, window, cx)
            })
            .await
            .unwrap();

        let (editor_1, buffer) = workspace.update_in(cx, |_, window, cx| {
            pane_1.update(cx, |pane_1, cx| {
                let editor = pane_1.active_item().unwrap().downcast::<Editor>().unwrap();
                assert_eq!(editor.read(cx).active_project_path(cx), Some(file1.clone()));
                let buffer = editor.update(cx, |editor, cx| {
                    editor.insert("dirt", window, cx);
                    editor.buffer().downgrade()
                });
                (editor.downgrade(), buffer)
            })
        });

        cx.dispatch_action(pane::SplitRight::default());
        let editor_2 = cx.update(|_, cx| {
            let pane_2 = workspace.read(cx).active_pane().clone();
            assert_ne!(pane_1, pane_2);

            let pane2_item = pane_2.read(cx).active_item().unwrap();
            assert_eq!(pane2_item.project_path(cx), Some(file1.clone()));

            pane2_item.downcast::<Editor>().unwrap().downgrade()
        });
        cx.dispatch_action(workspace::CloseActiveItem {
            save_intent: None,
            close_pinned: false,
        });

        cx.background_executor.run_until_parked();
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.panes().len(), 1);
            assert_eq!(workspace.active_pane(), &pane_1);
        });

        cx.dispatch_action(workspace::CloseActiveItem {
            save_intent: None,
            close_pinned: false,
        });
        cx.background_executor.run_until_parked();
        cx.simulate_prompt_answer("Don't Save");
        cx.background_executor.run_until_parked();

        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.panes().len(), 1);
            assert!(workspace.active_item(cx).is_none());
        });

        cx.background_executor
            .advance_clock(SERIALIZATION_THROTTLE_TIME);
        cx.update(|_, _| {});
        editor_1.assert_released();
        editor_2.assert_released();
        buffer.assert_released();
    }

    #[gpui::test]
    async fn test_editor_zoom_with_scroll_wheel(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/root"), json!({ "file.txt": "hello\nworld\n" }))
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(*window, cx);

        let mouse_position = point(px(250.), px(250.));

        let event_modifiers = {
            #[cfg(target_os = "macos")]
            {
                Modifiers {
                    platform: true,
                    ..Modifiers::default()
                }
            }

            #[cfg(not(target_os = "macos"))]
            {
                Modifiers {
                    control: true,
                    ..Modifiers::default()
                }
            }
        };

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_abs_path(
                    PathBuf::from(path!("/root/file.txt")),
                    OpenOptions::default(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();

        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        // mouse_wheel_zoom is disabled by default — zoom should not work.
        let initial_font_size =
            cx.update(|_, cx| ThemeSettings::get_global(cx).buffer_font_size(cx).as_f32());

        cx.simulate_event(gpui::ScrollEvent {
            position: mouse_position,
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(1.))),
            modifiers: event_modifiers,
            ..Default::default()
        });

        let font_size_after_disabled_zoom =
            cx.update(|_, cx| ThemeSettings::get_global(cx).buffer_font_size(cx).as_f32());

        assert_eq!(
            initial_font_size, font_size_after_disabled_zoom,
            "Editor buffer font-size should not change when mouse_wheel_zoom is disabled"
        );

        // Enable mouse_wheel_zoom and verify zoom works.
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.mouse_wheel_zoom = Some(true);
                });
            });
        });

        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        cx.simulate_event(gpui::ScrollEvent {
            position: mouse_position,
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(1.))),
            modifiers: event_modifiers,
            ..Default::default()
        });

        let increased_font_size =
            cx.update(|_, cx| ThemeSettings::get_global(cx).buffer_font_size(cx).as_f32());

        assert!(
            increased_font_size > initial_font_size,
            "Editor buffer font-size should have increased from scroll-zoom"
        );

        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        cx.simulate_event(gpui::ScrollEvent {
            position: mouse_position,
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-1.))),
            modifiers: event_modifiers,
            ..Default::default()
        });

        let decreased_font_size =
            cx.update(|_, cx| ThemeSettings::get_global(cx).buffer_font_size(cx).as_f32());

        assert!(
            decreased_font_size < increased_font_size,
            "Editor buffer font-size should have decreased from scroll-zoom"
        );

        // Disable mouse_wheel_zoom again and verify zoom stops working.
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.mouse_wheel_zoom = Some(false);
                });
            });
        });

        let font_size_before =
            cx.update(|_, cx| ThemeSettings::get_global(cx).buffer_font_size(cx).as_f32());

        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        cx.simulate_event(gpui::ScrollEvent {
            position: mouse_position,
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(1.))),
            modifiers: event_modifiers,
            ..Default::default()
        });

        let font_size_after =
            cx.update(|_, cx| ThemeSettings::get_global(cx).buffer_font_size(cx).as_f32());

        assert_eq!(
            font_size_before, font_size_after,
            "Editor buffer font-size should not change when mouse_wheel_zoom is re-disabled"
        );
    }

    #[gpui::test]
    async fn test_navigation(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    "a": {
                        "file1": "contents 1\n".repeat(20),
                        "file2": "contents 2\n".repeat(20),
                        "file3": "contents 3\n".repeat(20),
                    },
                }),
            )
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        project.update(cx, |project, _cx| project.languages().add(markdown_lang()));
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(*window, cx);
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let entries = cx.read(|cx| workspace.file_project_paths(cx));
        let file1 = entries[0].clone();
        let file2 = entries[1].clone();
        let file3 = entries[2].clone();

        let editor1 = workspace
            .update_in(cx, |w, window, cx| {
                w.open_path(file1.clone(), None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();
        workspace.update_in(cx, |_, window, cx| {
            editor1.update(cx, |editor, cx| {
                editor.change_selections(Default::default(), window, cx, |s| {
                    s.select_display_ranges([
                        DisplayPoint::new(DisplayRow(10), 0)..DisplayPoint::new(DisplayRow(10), 0)
                    ])
                });
            });
        });

        let editor2 = workspace
            .update_in(cx, |w, window, cx| {
                w.open_path(file2.clone(), None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();
        let editor3 = workspace
            .update_in(cx, |w, window, cx| {
                w.open_path(file3.clone(), None, true, window, cx)
            })
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();

        workspace
            .update_in(cx, |_, window, cx| {
                editor3.update(cx, |editor, cx| {
                    editor.change_selections(Default::default(), window, cx, |s| {
                        s.select_display_ranges([DisplayPoint::new(DisplayRow(12), 0)
                            ..DisplayPoint::new(DisplayRow(12), 0)])
                    });
                    editor.newline(&Default::default(), window, cx);
                    editor.newline(&Default::default(), window, cx);
                    editor.move_down(&Default::default(), window, cx);
                    editor.move_down(&Default::default(), window, cx);
                    editor.save(
                        SaveOptions {
                            format: true,
                            force_format: false,
                            autosave: false,
                        },
                        project.clone(),
                        window,
                        cx,
                    )
                })
            })
            .await
            .unwrap();
        workspace.update_in(cx, |_, window, cx| {
            editor3.update(cx, |editor, cx| {
                editor.set_scroll_position(point(0., 12.5), window, cx)
            });
        });
        assert_eq!(
            active_location(&workspace, cx),
            (file3.clone(), DisplayPoint::new(DisplayRow(16), 0), 12.5)
        );

        workspace
            .update_in(cx, |w, window, cx| {
                w.go_back(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file3.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
        );

        workspace
            .update_in(cx, |w, window, cx| {
                w.go_back(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file2.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
        );

        workspace
            .update_in(cx, |w, window, cx| {
                w.go_back(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file1.clone(), DisplayPoint::new(DisplayRow(10), 0), 0.)
        );

        workspace
            .update_in(cx, |w, window, cx| {
                w.go_back(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file1.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
        );

        // Go back one more time and ensure we don't navigate past the first item in the history.
        workspace
            .update_in(cx, |w, window, cx| {
                w.go_back(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file1.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
        );

        workspace
            .update_in(cx, |w, window, cx| {
                w.go_forward(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file1.clone(), DisplayPoint::new(DisplayRow(10), 0), 0.)
        );

        workspace
            .update_in(cx, |w, window, cx| {
                w.go_forward(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file2.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
        );

        // Go forward to an item that has been closed, ensuring it gets re-opened at the same
        // location.
        workspace
            .update_in(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    let editor3_id = editor3.entity_id();
                    drop(editor3);
                    pane.close_item_by_id(editor3_id, SaveIntent::Close, window, cx)
                })
            })
            .await
            .unwrap();
        workspace
            .update_in(cx, |w, window, cx| {
                w.go_forward(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file3.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
        );

        workspace
            .update_in(cx, |w, window, cx| {
                w.go_forward(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file3.clone(), DisplayPoint::new(DisplayRow(16), 0), 12.5)
        );

        workspace
            .update_in(cx, |w, window, cx| {
                w.go_back(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file3.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
        );

        workspace
            .update_in(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    let editor2_id = editor2.entity_id();
                    drop(editor2);
                    pane.close_item_by_id(editor2_id, SaveIntent::Close, window, cx)
                })
            })
            .await
            .unwrap();
        app_state
            .fs
            .remove_file(Path::new(path!("/root/a/file2")), Default::default())
            .await
            .unwrap();
        cx.background_executor.run_until_parked();

        workspace
            .update_in(cx, |w, window, cx| {
                w.go_back(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file1.clone(), DisplayPoint::new(DisplayRow(10), 0), 0.)
        );
        workspace
            .update_in(cx, |w, window, cx| {
                w.go_forward(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file3.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
        );

        // Modify file to collapse multiple nav history entries into the same location.
        // Ensure we don't visit the same location twice when navigating.
        workspace.update_in(cx, |_, window, cx| {
            editor1.update(cx, |editor, cx| {
                editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                    s.select_display_ranges([
                        DisplayPoint::new(DisplayRow(15), 0)..DisplayPoint::new(DisplayRow(15), 0)
                    ])
                })
            });
        });
        for _ in 0..5 {
            workspace.update_in(cx, |_, window, cx| {
                editor1.update(cx, |editor, cx| {
                    editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                        s.select_display_ranges([DisplayPoint::new(DisplayRow(3), 0)
                            ..DisplayPoint::new(DisplayRow(3), 0)])
                    });
                });
            });

            workspace.update_in(cx, |_, window, cx| {
                editor1.update(cx, |editor, cx| {
                    editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                        s.select_display_ranges([DisplayPoint::new(DisplayRow(13), 0)
                            ..DisplayPoint::new(DisplayRow(13), 0)])
                    });
                });
            });
        }
        workspace.update_in(cx, |_, window, cx| {
            editor1.update(cx, |editor, cx| {
                editor.transact(window, cx, |editor, window, cx| {
                    editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                        s.select_display_ranges([DisplayPoint::new(DisplayRow(2), 0)
                            ..DisplayPoint::new(DisplayRow(14), 0)])
                    });
                    editor.insert("", window, cx);
                })
            });
        });

        workspace.update_in(cx, |_, window, cx| {
            editor1.update(cx, |editor, cx| {
                editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                    s.select_display_ranges([
                        DisplayPoint::new(DisplayRow(1), 0)..DisplayPoint::new(DisplayRow(1), 0)
                    ])
                })
            });
        });
        workspace
            .update_in(cx, |w, window, cx| {
                w.go_back(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file1.clone(), DisplayPoint::new(DisplayRow(2), 0), 0.)
        );
        workspace
            .update_in(cx, |w, window, cx| {
                w.go_back(w.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();
        assert_eq!(
            active_location(&workspace, cx),
            (file1.clone(), DisplayPoint::new(DisplayRow(3), 0), 0.)
        );

        fn active_location(
            workspace: &Entity<Workspace>,
            cx: &mut VisualTestContext,
        ) -> (ProjectPath, DisplayPoint, f64) {
            workspace.update(cx, |workspace, cx| {
                let item = workspace.active_item(cx).unwrap();
                let editor = item.downcast::<Editor>().unwrap();

                editor.update(cx, |editor_ref, cx| {
                    let selections = editor_ref
                        .selections
                        .display_ranges(&editor_ref.display_snapshot(cx));
                    let scroll_position = editor_ref.scroll_position(cx);

                    (
                        editor_ref.active_project_path(cx).unwrap(),
                        selections[0].start,
                        scroll_position.y,
                    )
                })
            })
        }
    }

    #[gpui::test]
    async fn test_reopening_closed_items(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    "a": {
                        "file1": "",
                        "file2": "",
                        "file3": "",
                        "file4": "",
                    },
                }),
            )
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        project.update(cx, |project, _cx| project.languages().add(markdown_lang()));
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(*window, cx);
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let entries = cx.read(|cx| workspace.file_project_paths(cx));
        let file1 = entries[0].clone();
        let file2 = entries[1].clone();
        let file3 = entries[2].clone();
        let file4 = entries[3].clone();

        let file1_item_id = workspace
            .update_in(cx, |w, window, cx| {
                w.open_path(file1.clone(), None, true, window, cx)
            })
            .await
            .unwrap()
            .item_id();
        let file2_item_id = workspace
            .update_in(cx, |w, window, cx| {
                w.open_path(file2.clone(), None, true, window, cx)
            })
            .await
            .unwrap()
            .item_id();
        let file3_item_id = workspace
            .update_in(cx, |w, window, cx| {
                w.open_path(file3.clone(), None, true, window, cx)
            })
            .await
            .unwrap()
            .item_id();
        let file4_item_id = workspace
            .update_in(cx, |w, window, cx| {
                w.open_path(file4.clone(), None, true, window, cx)
            })
            .await
            .unwrap()
            .item_id();
        assert_eq!(active_path(&workspace, cx), Some(file4.clone()));

        // Close all the pane items in some arbitrary order.
        workspace
            .update_in(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(file1_item_id, SaveIntent::Close, window, cx)
                })
            })
            .await
            .unwrap();
        assert_eq!(active_path(&workspace, cx), Some(file4.clone()));

        workspace
            .update_in(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(file4_item_id, SaveIntent::Close, window, cx)
                })
            })
            .await
            .unwrap();
        assert_eq!(active_path(&workspace, cx), Some(file3.clone()));

        workspace
            .update_in(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(file2_item_id, SaveIntent::Close, window, cx)
                })
            })
            .await
            .unwrap();
        assert_eq!(active_path(&workspace, cx), Some(file3.clone()));
        workspace
            .update_in(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(file3_item_id, SaveIntent::Close, window, cx)
                })
            })
            .await
            .unwrap();

        assert_eq!(active_path(&workspace, cx), None);

        // Reopen all the closed items, ensuring they are reopened in the same order
        // in which they were closed.
        workspace
            .update_in(cx, Workspace::reopen_closed_item)
            .await
            .unwrap();
        assert_eq!(active_path(&workspace, cx), Some(file3.clone()));

        workspace
            .update_in(cx, Workspace::reopen_closed_item)
            .await
            .unwrap();
        assert_eq!(active_path(&workspace, cx), Some(file2.clone()));

        workspace
            .update_in(cx, Workspace::reopen_closed_item)
            .await
            .unwrap();
        assert_eq!(active_path(&workspace, cx), Some(file4.clone()));

        workspace
            .update_in(cx, Workspace::reopen_closed_item)
            .await
            .unwrap();
        assert_eq!(active_path(&workspace, cx), Some(file1.clone()));

        // Reopening past the last closed item is a no-op.
        workspace
            .update_in(cx, Workspace::reopen_closed_item)
            .await
            .unwrap();
        assert_eq!(active_path(&workspace, cx), Some(file1.clone()));

        // Reopening closed items doesn't interfere with navigation history.
        // Verify we can navigate back through the history after reopening items.
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.go_back(workspace.active_pane().downgrade(), window, cx)
            })
            .await
            .unwrap();

        // After go_back, we should be at a different file than file1
        let after_go_back = active_path(&workspace, cx);
        assert!(
            after_go_back.is_some() && after_go_back != Some(file1.clone()),
            "After go_back from file1, should be at a different file"
        );

        pane.read_with(cx, |pane, _| {
            assert!(pane.can_navigate_forward(), "Should be able to go forward");
        });

        fn active_path(
            workspace: &Entity<Workspace>,
            cx: &VisualTestContext,
        ) -> Option<ProjectPath> {
            workspace.read_with(cx, |workspace, cx| {
                let item = workspace.active_item(cx)?;
                item.project_path(cx)
            })
        }
    }

    fn init_keymap_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            let app_state = AppState::test(cx);

            theme_settings::init(theme::LoadThemes::JustBase, cx);
            client::init(&app_state.client, cx);
            workspace::init(app_state.clone(), cx);
            onboarding::init(cx);
            app_state
        })
    }

    actions!(test_only, [ActionA, ActionB]);

    /// The actions the emacs keymap resolves for `keystroke` in `context`.
    fn emacs_bindings_for(keystroke: &str, context: &str, cx: &mut TestAppContext) -> Vec<String> {
        base_keymap_bindings_for(
            "keymaps/default-linux.json",
            "keymaps/linux/emacs.json",
            keystroke,
            context,
            cx,
        )
    }

    /// The actions `base_keymap`, layered over `default_keymap`, resolves for `keystroke` in
    /// `context_stack`, which lists contexts outermost first, separated by ` > `.
    fn base_keymap_bindings_for(
        default_keymap: &str,
        base_keymap: &str,
        keystroke: &str,
        context_stack: &str,
        cx: &mut TestAppContext,
    ) -> Vec<String> {
        cx.update(|cx| {
            let mut bindings =
                settings::KeymapFile::load_asset_allow_partial_failure(default_keymap, cx).unwrap();
            for binding in &mut bindings {
                binding.set_meta(settings::KeybindSource::Default.meta());
            }
            let mut base_bindings =
                settings::KeymapFile::load_asset_allow_partial_failure(base_keymap, cx).unwrap();
            for binding in &mut base_bindings {
                binding.set_meta(settings::KeybindSource::Base.meta());
            }
            bindings.extend(base_bindings);

            let contexts = context_stack
                .split(" > ")
                .map(|context| gpui::KeyContext::parse(context).unwrap())
                .collect::<Vec<_>>();
            gpui::Keymap::new(bindings)
                .bindings_for_input(
                    &[gpui::Keystroke::parse_with_os(keystroke, cx.platform_info().os).unwrap()],
                    &contexts,
                )
                .0
                .iter()
                .map(|binding| binding.action().name().to_string())
                .collect()
        })
    }

    /// `editor::MoveDown` and `editor::MoveUp` propagate when the cursor doesn't move, which at the
    /// ends of a buffer let `ctrl-n` and `ctrl-p` fall through to the default bindings and open a
    /// new file / the file finder.
    #[gpui::test]
    fn test_emacs_cursor_keys_do_not_fall_back_to_default_bindings(cx: &mut TestAppContext) {
        init_keymap_test(cx);

        let ctrl_n = emacs_bindings_for("ctrl-n", "Workspace Editor", cx);
        assert!(
            ctrl_n.contains(&"editor::MoveDown".to_string()),
            "ctrl-n should still move down, got {ctrl_n:?}"
        );
        assert!(
            !ctrl_n.contains(&"workspace::NewFile".to_string()),
            "ctrl-n should not fall through to workspace::NewFile, got {ctrl_n:?}"
        );

        let ctrl_p = emacs_bindings_for("ctrl-p", "Workspace Editor", cx);
        assert!(
            ctrl_p.contains(&"editor::MoveUp".to_string()),
            "ctrl-p should still move up, got {ctrl_p:?}"
        );
        assert!(
            !ctrl_p.contains(&"file_finder::Toggle".to_string()),
            "ctrl-p should not fall through to file_finder::Toggle, got {ctrl_p:?}"
        );
    }

    /// The unbind above only targets `workspace::NewFile` / `file_finder::Toggle`, so the narrower
    /// `ctrl-n` and `ctrl-p` bindings still win where they apply.
    #[gpui::test]
    fn test_emacs_cursor_keys_keep_narrower_bindings(cx: &mut TestAppContext) {
        init_keymap_test(cx);

        let completions = "Workspace Editor showing_completions";
        assert_eq!(
            emacs_bindings_for("ctrl-n", completions, cx).first(),
            Some(&"editor::ContextMenuNext".to_string())
        );
        assert_eq!(
            emacs_bindings_for("ctrl-p", completions, cx).first(),
            Some(&"editor::ContextMenuPrevious".to_string())
        );

        let selection_mode = "Workspace Editor selection_mode";
        assert_eq!(
            emacs_bindings_for("ctrl-n", selection_mode, cx).first(),
            Some(&"editor::SelectDown".to_string())
        );
        assert_eq!(
            emacs_bindings_for("ctrl-p", selection_mode, cx).first(),
            Some(&"editor::SelectUp".to_string())
        );
    }

    /// The jetbrains keymap's `"shift-escape": null` has no context, so it matches at the focused
    /// element and hides any binding that only matches an ancestor, such as the panel around a
    /// focused child.
    #[gpui::test]
    fn test_jetbrains_shift_escape_closes_active_dock(cx: &mut TestAppContext) {
        init_keymap_test(cx);

        for (default_keymap, jetbrains_keymap) in [
            ("keymaps/default-linux.json", "keymaps/linux/jetbrains.json"),
            ("keymaps/default-macos.json", "keymaps/macos/jetbrains.json"),
        ] {
            for context_stack in [
                "Workspace > Dock > ProjectPanel",
                "Workspace > Dock > GitPanel",
                "Workspace > Dock > GitPanel CommitEditor > Editor",
                "Workspace > Dock > DebugPanel > DebugSessionItem > Pane > DebugConsole > Editor",
                "Workspace > Dock > DebugPanel > DebugSessionItem > Pane > VariableList",
            ] {
                let bindings = base_keymap_bindings_for(
                    default_keymap,
                    jetbrains_keymap,
                    "shift-escape",
                    context_stack,
                    cx,
                );
                assert_eq!(
                    bindings,
                    ["workspace::CloseActiveDock"],
                    "{jetbrains_keymap} in {context_stack}"
                );
            }
        }
    }

    #[gpui::test]
    async fn test_base_keymap(cx: &mut gpui::TestAppContext) {
        let executor = cx.executor();
        let app_state = init_keymap_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        // From the Atom keymap
        use workspace::ActivatePreviousPane;
        // From the JetBrains keymap
        use workspace::ActivatePreviousItem;
        // From the VSCode keymap
        use debugger_ui::Start;

        app_state
            .fs
            .save(
                paths::settings_file(),
                &r#"{"base_keymap": "Atom"}"#.into(),
                Default::default(),
            )
            .await
            .unwrap();

        app_state
            .fs
            .save(
                "/keymap.json".as_ref(),
                &r#"[{"bindings": {"backspace": "test_only::ActionA"}}]"#.into(),
                Default::default(),
            )
            .await
            .unwrap();
        executor.run_until_parked();
        cx.update(|cx| {
            let (keymap_rx, keymap_watcher) = watch_config_file(
                &executor,
                app_state.fs.clone(),
                PathBuf::from("/keymap.json"),
            );
            watch_settings_files(app_state.fs.clone(), cx);
            handle_keymap_file_changes(keymap_rx, keymap_watcher, cx);
        });
        window
            .update(cx, |_, _, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.register_action(|_, _: &ActionA, _window, _cx| {});
                    workspace.register_action(|_, _: &ActionB, _window, _cx| {});
                    workspace.register_action(|_, _: &ActivatePreviousPane, _window, _cx| {});
                    workspace.register_action(|_, _: &ActivatePreviousItem, _window, _cx| {});
                    cx.notify();
                });
            })
            .unwrap();
        executor.run_until_parked();
        // Test loading the keymap base at all
        assert_key_bindings_for(
            window.into(),
            cx,
            vec![("backspace", &ActionA), ("k", &ActivatePreviousPane)],
            line!(),
        );

        // Test modifying the users keymap, while retaining the base keymap
        app_state
            .fs
            .save(
                "/keymap.json".as_ref(),
                &r#"[{"bindings": {"backspace": "test_only::ActionB"}}]"#.into(),
                Default::default(),
            )
            .await
            .unwrap();

        executor.run_until_parked();

        assert_key_bindings_for(
            window.into(),
            cx,
            vec![("backspace", &ActionB), ("k", &ActivatePreviousPane)],
            line!(),
        );

        // Test modifying the base, while retaining the users keymap
        app_state
            .fs
            .save(
                paths::settings_file(),
                &r#"{"base_keymap": "JetBrains"}"#.into(),
                Default::default(),
            )
            .await
            .unwrap();

        executor.run_until_parked();

        assert_key_bindings_for(
            window.into(),
            cx,
            vec![
                ("backspace", &ActionB),
                ("{", &ActivatePreviousItem::default()),
            ],
            line!(),
        );

        // Test the VSCode keymap overlay
        app_state
            .fs
            .save(
                paths::settings_file(),
                &r#"{"base_keymap": "VSCode"}"#.into(),
                Default::default(),
            )
            .await
            .unwrap();

        executor.run_until_parked();

        window
            .update(cx, |_, _, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.register_action(|_, _: &Start, _window, _cx| {});
                    cx.notify();
                });
            })
            .unwrap();
        executor.run_until_parked();

        assert_key_bindings_for(
            window.into(),
            cx,
            vec![("backspace", &ActionB), ("f5", &Start)],
            line!(),
        );
    }

    #[gpui::test]
    async fn test_disabled_keymap_binding(cx: &mut gpui::TestAppContext) {
        let executor = cx.executor();
        let app_state = init_keymap_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        // From the Atom keymap
        use workspace::ActivatePreviousPane;
        // From the JetBrains keymap
        use diagnostics::Deploy;

        window
            .update(cx, |_, _, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.register_action(|_, _: &ActionA, _window, _cx| {});
                    workspace.register_action(|_, _: &ActionB, _window, _cx| {});
                    workspace.register_action(|_, _: &Deploy, _window, _cx| {});
                    cx.notify();
                });
            })
            .unwrap();
        app_state
            .fs
            .save(
                paths::settings_file(),
                &r#"{"base_keymap": "Atom"}"#.into(),
                Default::default(),
            )
            .await
            .unwrap();
        app_state
            .fs
            .save(
                "/keymap.json".as_ref(),
                &r#"[{"bindings": {"backspace": "test_only::ActionA"}}]"#.into(),
                Default::default(),
            )
            .await
            .unwrap();

        cx.update(|cx| {
            let (keymap_rx, keymap_watcher) = watch_config_file(
                &executor,
                app_state.fs.clone(),
                PathBuf::from("/keymap.json"),
            );

            watch_settings_files(app_state.fs.clone(), cx);
            handle_keymap_file_changes(keymap_rx, keymap_watcher, cx);
        });

        cx.background_executor.run_until_parked();

        cx.background_executor.run_until_parked();
        // Test loading the keymap base at all
        assert_key_bindings_for(
            window.into(),
            cx,
            vec![("backspace", &ActionA), ("k", &ActivatePreviousPane)],
            line!(),
        );

        // Test disabling the key binding for the base keymap
        app_state
            .fs
            .save(
                "/keymap.json".as_ref(),
                &r#"[{"bindings": {"backspace": null}}]"#.into(),
                Default::default(),
            )
            .await
            .unwrap();

        cx.background_executor.run_until_parked();

        assert_key_bindings_for(
            window.into(),
            cx,
            vec![("k", &ActivatePreviousPane)],
            line!(),
        );

        // Test modifying the base, while retaining the users keymap
        app_state
            .fs
            .save(
                paths::settings_file(),
                &r#"{"base_keymap": "JetBrains"}"#.into(),
                Default::default(),
            )
            .await
            .unwrap();

        cx.background_executor.run_until_parked();

        assert_key_bindings_for(window.into(), cx, vec![("6", &Deploy)], line!());
    }

    #[gpui::test]
    async fn test_generate_keymap_json_schema_for_registered_actions(
        cx: &mut gpui::TestAppContext,
    ) {
        init_keymap_test(cx);
        cx.update(|cx| {
            // Make sure it doesn't panic.
            KeymapFile::generate_json_schema_for_registered_actions(cx);
        });
    }

    /// Checks that action namespaces are the expected set. The purpose of this is to prevent typos
    /// and let you know when introducing a new namespace.
    #[gpui::test]
    async fn test_action_namespaces(cx: &mut gpui::TestAppContext) {
        use itertools::Itertools;

        init_keymap_test(cx);
        cx.update(|cx| {
            let all_actions = cx.all_action_names();

            let mut actions_without_namespace = Vec::new();
            let all_namespaces = all_actions
                .iter()
                .filter_map(|action_name| {
                    let namespace = action_name
                        .split("::")
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .skip(1)
                        .rev()
                        .join("::");
                    if namespace.is_empty() {
                        actions_without_namespace.push(*action_name);
                    }
                    if &namespace == "test_only" || &namespace == "stories" {
                        None
                    } else {
                        Some(namespace)
                    }
                })
                .sorted()
                .dedup()
                .collect::<Vec<_>>();
            assert_eq!(actions_without_namespace, Vec::<&str>::new());

            let expected_namespaces = vec![
                "action",
                "activity_indicator",
                "agent",
                "agents_sidebar",
                "app_menu",
                "assistant",
                "assistant2",
                "auto_update",
                "branch_picker",
                "bedrock",
                "branches",
                "buffer_search",
                "call_hierarchy",
                "channel_modal",
                "cli",
                "client",
                "collab",
                "collab_panel",
                "command_palette",
                "console",
                "context_server",
                "copilot",
                "copilot_edit_predictions",
                "debug_panel",
                "debugger",
                "dev",
                "diagnostics",
                "edit_prediction",
                "editor",
                "encoding_selector",
                "feedback",
                "file_finder",
                "git",
                "git_graph",
                "git_panel",
                "git_picker",
                "go_to_line",
                "highlights_tree_view",
                "icon_theme_selector",
                "image_viewer",
                "inline_assistant",
                "journal",
                "keymap_editor",
                "keystroke_input",
                "language_selector",
                "welcome",
                "line_ending_selector",
                "lsp_command_selector",
                "lsp_tool",
                "markdown",
                "menu",
                "multi_workspace",
                "new_process_modal",
                "notebook",
                "onboarding",
                "outline",
                "outline_panel",
                "pane",
                "picker",
                "project_bookmarks",
                "project_panel",
                "project_search",
                "project_symbols",
                "projects",
                "recent_projects",
                "remote_debug",
                "repl",
                "search",
                "settings_editor",
                "settings_profile_selector",
                "skill_creator",
                "snippets",
                "stash_picker",
                "svg",
                "syntax_tree_view",
                "tab_switcher",
                "tabular_data",
                "task",
                "terminal",
                "terminal_panel",
                "text_finder",
                "theme",
                "theme_selector",
                "toast",
                "toolchain",
                "variable_list",
                "vim",
                "which_key",
                "window",
                "workspace",
                "worktree_picker",
                "zed",
                "zed_actions",
                "zed_predict_onboarding",
                "zeta",
            ];
            assert_eq!(
                all_namespaces,
                expected_namespaces
                    .into_iter()
                    .map(|namespace| namespace.to_string())
                    .sorted()
                    .collect::<Vec<_>>()
            );
        });
    }

    #[gpui::test]
    fn test_bundled_settings_and_themes(cx: &mut App) {
        cx.text_system()
            .add_fonts(vec![
                Assets
                    .load("fonts/lilex/Lilex-Regular.ttf")
                    .unwrap()
                    .unwrap(),
                Assets
                    .load("fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf")
                    .unwrap()
                    .unwrap(),
            ])
            .unwrap();
        let themes = ThemeRegistry::default();
        settings::init(cx);
        theme_settings::init(theme::LoadThemes::JustBase, cx);

        let mut has_default_theme = false;
        for theme_name in themes.list().into_iter().map(|meta| meta.name) {
            let theme = themes.get(&theme_name).unwrap();
            assert_eq!(theme.name, theme_name);
            if theme.name.as_ref() == "One Dark" {
                has_default_theme = true;
            }
        }
        assert!(has_default_theme);
    }

    #[gpui::test]
    async fn test_bundled_files_editor(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        cx.update(init);

        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let _window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        cx.update(|cx| {
            cx.dispatch_action(&OpenDefaultSettings);
        });
        cx.run_until_parked();

        assert_eq!(cx.read(|cx| cx.windows().len()), 1);

        let multi_workspace = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        let active_editor = multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace
                    .workspace()
                    .update(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
            })
            .unwrap();
        assert!(
            active_editor.is_some(),
            "Settings action should have opened an editor with the default file contents"
        );

        let active_editor = active_editor.unwrap();
        assert!(
            active_editor.read_with(cx, |editor, cx| editor.read_only(cx)),
            "Default settings should be readonly"
        );
        assert!(
            active_editor.read_with(cx, |editor, cx| editor.buffer().read(cx).read_only()),
            "The underlying buffer should also be readonly for the shipped default settings"
        );
    }

    #[gpui::test]
    async fn test_bundled_files_reuse_existing_editor(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        cx.update(init);

        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let _window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        cx.update(|cx| {
            cx.dispatch_action(&OpenDefaultSettings);
        });
        cx.run_until_parked();

        let multi_workspace = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        let first_item_id = multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace
                        .active_item(cx)
                        .expect("default settings should be open")
                        .item_id()
                })
            })
            .unwrap();

        cx.update(|cx| {
            cx.dispatch_action(&OpenDefaultSettings);
        });
        cx.run_until_parked();

        let (second_item_id, item_count) = multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let pane = workspace.active_pane().read(cx);
                    (
                        pane.active_item()
                            .expect("default settings should still be open")
                            .item_id(),
                        pane.items_len(),
                    )
                })
            })
            .unwrap();

        assert_eq!(first_item_id, second_item_id);
        assert_eq!(item_count, 1);
    }

    #[gpui::test]
    async fn test_bundled_languages(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        env_logger::builder().is_test(true).try_init().ok();
        let settings = cx.update(SettingsStore::test);
        cx.set_global(settings);
        let languages = LanguageRegistry::test(cx.executor());
        let languages = Arc::new(languages);
        let node_runtime = cx.new(|_| managed_resources::ManagedResourceStore::default());
        cx.update(|cx| {
            languages::init(languages.clone(), fs, node_runtime, cx);
        });
        for name in languages.language_names() {
            languages
                .language_for_name(name.as_ref())
                .await
                .with_context(|| format!("language name {name}"))
                .unwrap();
        }
        cx.run_until_parked();
    }

    pub(crate) fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
        init_test_with_state(cx, cx.update(AppState::test))
    }

    fn set_file_scan_depth(cx: &mut TestAppContext, depth: u32) {
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.file_scan_depth = Some(depth);
                });
            });
        });
    }

    fn init_test_with_state(
        cx: &mut TestAppContext,
        mut app_state: Arc<AppState>,
    ) -> Arc<AppState> {
        cx.update(move |cx| {
            env_logger::builder().is_test(true).try_init().ok();

            let state = Arc::get_mut(&mut app_state).unwrap();
            state.build_window_options = build_window_options;
            app_state.languages.add(markdown_lang());

            gpui_tokio::init(cx);
            AppState::set_global(app_state.clone(), cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            audio::init(cx);
            channel::init(&app_state.client, app_state.user_store.clone(), cx);
            call::init(app_state.client.clone(), app_state.user_store.clone(), cx);
            notifications::init(app_state.client.clone(), app_state.user_store.clone(), cx);
            workspace::init(app_state.clone(), cx);
            release_channel::init(Version::new(0, 0, 0), cx);
            command_palette::init(cx);
            editor::init(cx);
            collab_ui::init(&app_state, cx);
            git_ui::init(cx);
            project_panel::init(cx);
            outline_panel::init(cx);
            terminal_view::init(cx);
            let credentials_provider = zed_credentials_provider::global(cx);
            copilot_chat::init(
                app_state.client.http_client(),
                credentials_provider,
                copilot_chat::CopilotChatConfiguration::default(),
                cx,
            );
            image_viewer::init(cx);
            language_model::init(cx);
            client::RefreshLlmTokenListener::register(
                app_state.client.clone(),
                app_state.user_store.clone(),
                cx,
            );
            language_models::init(app_state.user_store.clone(), app_state.client.clone(), cx);
            web_search::init(cx);
            web_search_providers::init(app_state.client.clone(), app_state.user_store.clone(), cx);
            let prompt_builder = PromptBuilder::load(app_state.fs.clone(), false, cx);
            project::AgentRegistryStore::init_global(
                cx,
                app_state.fs.clone(),
                app_state.client.http_client(),
            );
            agent_ui::init(
                app_state.fs.clone(),
                prompt_builder,
                app_state.languages.clone(),
                true,
                false,
                cx,
            );

            repl::init(app_state.fs.clone(), cx);
            repl::notebook::init(cx);
            tasks_ui::init(cx);
            project::debugger::breakpoint_store::BreakpointStore::init(
                &app_state.client.clone().into(),
            );
            project::debugger::dap_store::DapStore::init(&app_state.client.clone().into(), cx);
            debugger_ui::init(cx);
            initialize_workspace(app_state.clone(), cx);
            search::init(cx);
            lsp_locations::init(cx);
            cx.set_global(workspace::PaneSearchBarCallbacks {
                setup_search_bar: |languages, toolbar, window, cx| {
                    let search_bar =
                        cx.new(|cx| search::BufferSearchBar::new(languages, window, cx));
                    toolbar.update(cx, |toolbar, cx| {
                        toolbar.add_item(search_bar, window, cx);
                    });
                },
                wrap_div_with_search_actions: search::buffer_search::register_pane_search_actions,
            });
            app_state
        })
    }

    #[track_caller]
    fn assert_key_bindings_for(
        window: AnyWindowHandle,
        cx: &TestAppContext,
        actions: Vec<(&'static str, &dyn Action)>,
        line: u32,
    ) {
        let available_actions = cx
            .update(|cx| window.update(cx, |_, window, cx| window.available_actions(cx)))
            .unwrap();
        for (key, action) in actions {
            let bindings = cx
                .update(|cx| window.update(cx, |_, window, _| window.bindings_for_action(action)))
                .unwrap();
            // assert that...
            assert!(
                available_actions.iter().any(|bound_action| {
                    // actions match...
                    bound_action.partial_eq(action)
                }),
                "On {} Failed to find {}",
                line,
                action.name(),
            );
            assert!(
                // and key strokes contain the given key
                bindings
                    .into_iter()
                    .any(|binding| binding.keystrokes().iter().any(|k| k.key() == key)),
                "On {} Failed to find {} with key binding {}",
                line,
                action.name(),
                key
            );
        }
    }

    #[gpui::test]
    async fn test_opening_project_settings_when_excluded(cx: &mut gpui::TestAppContext) {
        // Use the proper initialization for runtime state
        let app_state = init_keymap_test(cx);

        eprintln!("Running test_opening_project_settings_when_excluded");

        // 1. Set up a project with some project settings
        let settings_init =
            r#"{ "UNIQUEVALUE": true, "git": { "inline_blame": { "enabled": false } } }"#;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                Path::new("/root"),
                json!({
                    ".zed": {
                        "settings.json": settings_init
                    }
                }),
            )
            .await;

        eprintln!("Created project with .zed/settings.json containing UNIQUEVALUE");

        // 2. Create a project with the file system and load it
        let project = Project::test(app_state.fs.clone(), [Path::new("/root")], cx).await;

        // Save original settings content for comparison
        let original_settings = app_state
            .fs
            .load(Path::new("/root/.zed/settings.json"))
            .await
            .unwrap();

        let original_settings_str = original_settings.clone();

        // Verify settings exist on disk and have expected content
        eprintln!("Original settings content: {}", original_settings_str);
        assert!(
            original_settings_str.contains("UNIQUEVALUE"),
            "Test setup failed - settings file doesn't contain our marker"
        );

        // 3. Add .zed to file scan exclusions in user settings
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |worktree_settings| {
                worktree_settings.project.worktree.file_scan_exclusions =
                    Some(SplicingVec::from(vec![".zed".to_string()]));
            });
        });

        eprintln!("Added .zed to file_scan_exclusions in settings");

        // 4. Run tasks to apply settings
        cx.background_executor.run_until_parked();

        // 5. Critical: Verify .zed is actually excluded from worktree
        let worktree = cx.update(|cx| project.read(cx).worktrees(cx).next().unwrap());

        let has_zed_entry =
            cx.update(|cx| worktree.read(cx).entry_for_path(rel_path(".zed")).is_some());

        eprintln!(
            "Is .zed directory visible in worktree after exclusion: {}",
            has_zed_entry
        );

        // This assertion verifies the test is set up correctly to show the bug
        // If .zed is not excluded, the test will fail here
        assert!(
            !has_zed_entry,
            "Test precondition failed: .zed directory should be excluded but was found in worktree"
        );

        // 6. Create workspace and trigger the actual function that causes the bug
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    // Call the exact function that contains the bug
                    eprintln!("About to call open_project_settings_file");
                    open_project_settings_file(workspace, &OpenProjectSettingsFile, window, cx);
                });
            })
            .unwrap();

        // 7. Run background tasks until completion
        cx.background_executor.run_until_parked();

        // 8. Verify file contents after calling function
        let new_content = app_state
            .fs
            .load(Path::new("/root/.zed/settings.json"))
            .await
            .unwrap();

        let new_content_str = new_content;
        eprintln!("New settings content: {}", new_content_str);

        // The bug causes the settings to be overwritten with empty settings
        // So if the unique value is no longer present, the bug has been reproduced
        let bug_exists = !new_content_str.contains("UNIQUEVALUE");
        eprintln!("Bug reproduced: {}", bug_exists);

        // This assertion should fail if the bug exists - showing the bug is real
        assert!(
            new_content_str.contains("UNIQUEVALUE"),
            "BUG FOUND: Project settings were overwritten when opening via command - original custom content was lost"
        );
    }

    #[gpui::test]
    async fn test_disable_ai_crash(cx: &mut gpui::TestAppContext) {
        let app_state = init_test(cx);
        cx.update(init);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let _window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        cx.run_until_parked();

        cx.update(|cx| {
            SettingsStore::update_global(cx, |settings_store, cx| {
                settings_store.update_user_settings(cx, |settings| {
                    settings.project.disable_ai = Some(SaturatingBool(true));
                });
            });
        });

        cx.run_until_parked();

        // If this panics, the test has failed
    }

    #[gpui::test]
    async fn test_invalid_global_tasks_file_shows_notification_on_startup(
        cx: &mut gpui::TestAppContext,
    ) {
        let app_state = init_test(cx);
        let tasks_file_path = paths::tasks_file().as_path();
        app_state
            .fs
            .create_dir(tasks_file_path.parent().unwrap())
            .await
            .unwrap();
        app_state
            .fs
            .save(
                tasks_file_path,
                &r#"[{ "label": "first" }] [{ "label": "trailing garbage" }]"#.into(),
                Default::default(),
            )
            .await
            .unwrap();

        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        cx.run_until_parked();

        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let notification_id = NotificationId::Named("invalid-global-tasks-file".into());
        let shown_notifications = workspace.read_with(cx, |workspace, _| {
            workspace
                .notification_ids()
                .into_iter()
                .filter(|id| *id == notification_id)
                .count()
        });
        assert_eq!(
            shown_notifications, 1,
            "invalid global tasks file at startup should show an app notification"
        );

        app_state
            .fs
            .save(
                tasks_file_path,
                &r#"[{ "label": "first", "command": "echo" }]"#.into(),
                Default::default(),
            )
            .await
            .unwrap();
        cx.run_until_parked();

        let shown_notifications = workspace.read_with(cx, |workspace, _| {
            workspace
                .notification_ids()
                .into_iter()
                .filter(|id| *id == notification_id)
                .count()
        });
        assert_eq!(
            shown_notifications, 0,
            "fixing the global tasks file should dismiss the notification"
        );
    }

    #[gpui::test]
    async fn test_disable_ai_filters_keybindings(cx: &mut gpui::TestAppContext) {
        let _app_state = init_keymap_test(cx);

        // With AI enabled, the default keymap should include the assistant
        // bindings that intercept e.g. ctrl-enter in the editor.
        cx.update(load_default_keymap);
        cx.update(|cx| {
            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            let has_ai_binding = keymap.bindings().any(|binding| is_ai_keybinding(binding));
            assert!(
                has_ai_binding,
                "expected AI-namespaced bindings in the default keymap before disabling AI"
            );
        });

        cx.update(|cx| {
            SettingsStore::update_global(cx, |settings_store, cx| {
                settings_store.update_user_settings(cx, |settings| {
                    settings.project.disable_ai = Some(SaturatingBool(true));
                });
            });
        });

        // The default keymap should drop every AI-namespaced binding so that
        // lower-precedence editor defaults can run instead.
        cx.update(|cx| {
            cx.clear_key_bindings();
            load_default_keymap(cx);
        });
        cx.update(|cx| {
            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            if let Some(binding) = keymap.bindings().find(|b| is_ai_keybinding(b)) {
                panic!(
                    "expected no AI-namespaced bindings after disabling AI, but found `{}`",
                    binding.action().name()
                );
            }
        });

        // User-defined bindings to AI actions should also be filtered.
        let user_binding = KeyBinding::new(
            "ctrl-enter",
            zed_actions::assistant::InlineAssist { prompt: None },
            None,
        );
        cx.update(|cx| reload_keymaps(cx, vec![user_binding]));
        cx.update(|cx| {
            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            if let Some(binding) = keymap.bindings().find(|b| is_ai_keybinding(b)) {
                panic!(
                    "expected user binding `{}` to be filtered when AI is disabled",
                    binding.action().name()
                );
            }
        });
    }

    #[gpui::test]
    async fn test_prefer_focused_window(cx: &mut gpui::TestAppContext) {
        let app_state = init_test(cx);
        let paths = [PathBuf::from(path!("/dir/document.txt"))];

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/dir"),
                json!({
                    "document.txt": "Some of the documentation's content."
                }),
            )
            .await;

        let project_a = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        let window_a = cx.add_window({
            let project = project_a.clone();
            |window, cx| MultiWorkspace::test_new(project, window, cx)
        });

        let project_b = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        let window_b = cx.add_window({
            let project = project_b.clone();
            |window, cx| MultiWorkspace::test_new(project, window, cx)
        });

        let project_c = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        let window_c = cx.add_window({
            let project = project_c.clone();
            |window, cx| MultiWorkspace::test_new(project, window, cx)
        });

        for window in [window_a, window_b, window_c] {
            let _ = cx.update_window(*window, |_, window, _| {
                window.activate_window();
            });

            cx.update(|cx| {
                let open_options = OpenOptions {
                    wait: true,
                    ..Default::default()
                };

                workspace::open_paths(&paths, app_state.clone(), open_options, cx)
            })
            .await
            .unwrap();

            cx.update_window(*window, |_, window, _| assert!(window.is_window_active()))
                .unwrap();

            let _ = window.read_with(cx, |multi_workspace, cx| {
                let pane = multi_workspace.workspace().read(cx).active_pane().read(cx);
                let project_path = pane.active_item().unwrap().project_path(cx).unwrap();

                assert_eq!(
                    project_path.path.as_ref().as_std_path().to_str().unwrap(),
                    path!("document.txt")
                )
            });
        }
    }

    #[gpui::test]
    async fn test_open_paths_switches_to_best_workspace(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "dir1": {
                        "a.txt": "content a"
                    },
                    "dir2": {
                        "b.txt": "content b"
                    },
                    "dir3": {
                        "c.txt": "content c"
                    }
                }),
            )
            .await;

        // Create a window with workspace 0 containing /dir1
        let project1 = Project::test(app_state.fs.clone(), [path!("/dir1").as_ref()], cx).await;

        let window = cx.add_window({
            let project = project1.clone();
            |window, cx| MultiWorkspace::test_new(project, window, cx)
        });
        window
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.open_sidebar(cx);
            })
            .unwrap();

        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 1, "Should start with 1 window");

        // Create workspace 2 with /dir2
        let project2 = Project::test(app_state.fs.clone(), [path!("/dir2").as_ref()], cx).await;
        let workspace2 = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project2.clone(), window, cx)
            })
            .unwrap();

        // Create workspace 3 with /dir3
        let project3 = Project::test(app_state.fs.clone(), [path!("/dir3").as_ref()], cx).await;
        let workspace3 = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project3.clone(), window, cx)
            })
            .unwrap();

        let workspace1 = window
            .read_with(cx, |multi_workspace, _| {
                multi_workspace.workspaces().next().unwrap().clone()
            })
            .unwrap();

        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(workspace2.clone(), None, window, cx);
                multi_workspace.activate(workspace3.clone(), None, window, cx);
                // Switch back to workspace1 for test setup
                multi_workspace.activate(workspace1.clone(), None, window, cx);
                assert_eq!(multi_workspace.workspace(), &workspace1);
            })
            .unwrap();

        cx.run_until_parked();

        // Verify setup: 3 workspaces, workspace 0 active, still 1 window
        window
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(multi_workspace.workspaces().count(), 3);
                assert_eq!(multi_workspace.workspace(), &workspace1);
            })
            .unwrap();
        assert_eq!(cx.windows().len(), 1);

        // Open a file in /dir3 - should switch to workspace 3 (not just "the other one")
        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/dir3/c.txt"))],
                app_state.clone(),
                OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        cx.run_until_parked();

        // Verify workspace 2 is active and file opened there
        window
            .read_with(cx, |multi_workspace, cx| {
                assert_eq!(
                    multi_workspace.workspace(),
                    &workspace3,
                    "Should have switched to workspace 3 which contains /dir3"
                );
                let active_item = multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .active_item()
                    .expect("Should have an active item");
                assert_eq!(active_item.tab_content_text(0, cx), "c.txt");
            })
            .unwrap();
        assert_eq!(cx.windows().len(), 1, "Should reuse existing window");

        // Open a file in /dir2 - should switch to workspace 2
        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/dir2/b.txt"))],
                app_state.clone(),
                OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        cx.run_until_parked();

        // Verify workspace 1 is active and file opened there
        window
            .read_with(cx, |multi_workspace, cx| {
                assert_eq!(
                    multi_workspace.workspace(),
                    &workspace2,
                    "Should have switched to workspace 2 which contains /dir2"
                );
                let active_item = multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .active_item()
                    .expect("Should have an active item");
                assert_eq!(active_item.tab_content_text(0, cx), "b.txt");
            })
            .unwrap();

        // Verify c.txt is still in workspace 3 (file opened in correct workspace, not active one)
        workspace3.read_with(cx, |workspace, cx| {
            let active_item = workspace
                .active_pane()
                .read(cx)
                .active_item()
                .expect("Workspace 2 should have an active item");
            assert_eq!(
                active_item.tab_content_text(0, cx),
                "c.txt",
                "c.txt should have been opened in workspace 3, not the active workspace"
            );
        });

        assert_eq!(cx.windows().len(), 1, "Should still have only 1 window");

        // Open a file in /dir1 - should switch back to workspace 0
        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/dir1/a.txt"))],
                app_state.clone(),
                OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        cx.run_until_parked();

        // Verify workspace 0 is active and file opened there
        window
            .read_with(cx, |multi_workspace, cx| {
                assert_eq!(
                    multi_workspace.workspace(),
                    &workspace1,
                    "Should have switched back to workspace 0 which contains /dir1"
                );
                let active_item = multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .active_item()
                    .expect("Should have an active item");
                assert_eq!(active_item.tab_content_text(0, cx), "a.txt");
            })
            .unwrap();
        assert_eq!(cx.windows().len(), 1, "Should still have only 1 window");
    }

    #[gpui::test]
    async fn test_open_paths_in_gitignored_dir_opens_new_workspace(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/project"),
                json!({
                    ".git": {},
                    ".gitignore": ".checkouts/\n",
                    "src": {
                        "main.rs": "fn main() {}"
                    },
                    ".checkouts": {
                        "worktrees": {
                            "foo": {
                                "README.md": "hello"
                            }
                        }
                    }
                }),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/project"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        // Opening a directory inside a gitignored folder must not be treated
        // as contained by the open project: its contents were never scanned,
        // and it may be an independent checkout (e.g. a git worktree kept in
        // an ignored directory). It should become its own workspace root
        // instead.
        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/project/.checkouts/worktrees/foo"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        cx.run_until_parked();

        let workspace_roots = cx.update(|cx| {
            cx.windows()
                .into_iter()
                .filter_map(|window| window.downcast::<MultiWorkspace>())
                .flat_map(|window| {
                    let mut roots = Vec::new();
                    if let Ok(multi_workspace) = window.read(cx) {
                        for workspace in multi_workspace.workspaces() {
                            roots.push(
                                workspace
                                    .read(cx)
                                    .worktrees(cx)
                                    .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                                    .collect::<Vec<_>>(),
                            );
                        }
                    }
                    roots
                })
                .collect::<Vec<_>>()
        });
        assert!(
            workspace_roots.contains(&vec![PathBuf::from(path!(
                "/project/.checkouts/worktrees/foo"
            ))]),
            "the gitignored directory should be the root of its own workspace, got {workspace_roots:?}"
        );
        assert!(
            workspace_roots.contains(&vec![PathBuf::from(path!("/project"))]),
            "the original project workspace should be unchanged, got {workspace_roots:?}"
        );
    }

    #[gpui::test]
    async fn test_quit_checks_all_workspaces_for_dirty_items(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        cx.update(init);

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "dir1": {
                        "a.txt": "content a"
                    },
                    "dir2": {
                        "b.txt": "content b"
                    },
                    "dir3": {
                        "c.txt": "content c"
                    }
                }),
            )
            .await;

        // === Setup Window 1 with two workspaces ===
        let project1 = Project::test(app_state.fs.clone(), [path!("/dir1").as_ref()], cx).await;
        let window1 = cx.add_window({
            let project = project1.clone();
            |window, cx| MultiWorkspace::test_new(project, window, cx)
        });
        window1
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.open_sidebar(cx);
            })
            .unwrap();

        cx.run_until_parked();

        let project2 = Project::test(app_state.fs.clone(), [path!("/dir2").as_ref()], cx).await;
        let workspace1_1 = window1
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let workspace1_2 = window1
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project2.clone(), window, cx)
            })
            .unwrap();

        window1
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(workspace1_2.clone(), None, window, cx);
                multi_workspace.activate(workspace1_1.clone(), None, window, cx);
            })
            .unwrap();

        // === Setup Window 2 with one workspace ===
        let project3 = Project::test(app_state.fs.clone(), [path!("/dir3").as_ref()], cx).await;
        let window2 = cx.add_window({
            let project = project3.clone();
            |window, cx| MultiWorkspace::test_new(project, window, cx)
        });
        window2
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.open_sidebar(cx);
            })
            .unwrap();

        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 2);

        // === Case 1: Active workspace has dirty item, quit can be cancelled ===
        let worktree1_id = project1.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        let editor1 = window1
            .update(cx, |_, window, cx| {
                workspace1_1.update(cx, |workspace, cx| {
                    workspace.open_path((worktree1_id, rel_path("a.txt")), None, true, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();

        window1
            .update(cx, |_, window, cx| {
                editor1.update(cx, |editor, cx| {
                    editor.insert("dirty in active workspace", window, cx);
                });
            })
            .unwrap();

        cx.run_until_parked();

        // Verify workspace1_1 is active
        window1
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(multi_workspace.workspace(), &workspace1_1);
            })
            .unwrap();

        window1
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();

        cx.dispatch_action(*window1, Quit);
        cx.run_until_parked();

        assert!(
            cx.has_pending_prompt(),
            "Case 1: Should prompt to save dirty item in active workspace"
        );

        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();

        assert_eq!(
            cx.windows().len(),
            2,
            "Case 1: Windows should still exist after cancelling quit"
        );

        // Clean up Case 1: Close the dirty item without saving
        let close_task = window1
            .update(cx, |_, window, cx| {
                workspace1_1.update(cx, |workspace, cx| {
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.close_active_item(&Default::default(), window, cx)
                    })
                })
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_prompt_answer("Don't Save");
        close_task.await.ok();
        cx.run_until_parked();

        // === Case 2: Non-active workspace (same window) has dirty item ===
        let worktree2_id = project2.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        let editor2 = window1
            .update(cx, |_, window, cx| {
                workspace1_2.update(cx, |workspace, cx| {
                    workspace.open_path((worktree2_id, rel_path("b.txt")), None, true, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();

        window1
            .update(cx, |_, window, cx| {
                editor2.update(cx, |editor, cx| {
                    editor.insert("dirty in non-active workspace", window, cx);
                });
            })
            .unwrap();

        cx.run_until_parked();

        // Verify workspace1_1 is still active (not workspace1_2 with dirty item)
        window1
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(multi_workspace.workspace(), &workspace1_1);
            })
            .unwrap();

        window1
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();

        cx.dispatch_action(*window1, Quit);
        cx.run_until_parked();

        // Verify the non-active workspace got activated to show the dirty item
        window1
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(
                    multi_workspace.workspace(),
                    &workspace1_2,
                    "Case 2: Non-active workspace should be activated when it has dirty item"
                );
            })
            .unwrap();

        assert!(
            cx.has_pending_prompt(),
            "Case 2: Should prompt to save dirty item in non-active workspace"
        );

        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();

        assert_eq!(
            cx.windows().len(),
            2,
            "Case 2: Windows should still exist after cancelling quit"
        );

        // Clean up Case 2: Close the dirty item without saving
        let close_task = window1
            .update(cx, |_, window, cx| {
                workspace1_2.update(cx, |workspace, cx| {
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.close_active_item(&Default::default(), window, cx)
                    })
                })
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_prompt_answer("Don't Save");
        close_task.await.ok();
        cx.run_until_parked();

        // === Case 3: Non-active window has dirty item ===
        let workspace3 = window2
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        let worktree3_id = project3.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        let editor3 = window2
            .update(cx, |_, window, cx| {
                workspace3.update(cx, |workspace, cx| {
                    workspace.open_path((worktree3_id, rel_path("c.txt")), None, true, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();

        window2
            .update(cx, |_, window, cx| {
                editor3.update(cx, |editor, cx| {
                    editor.insert("dirty in other window", window, cx);
                });
            })
            .unwrap();

        cx.run_until_parked();

        // Activate window1 explicitly (editing in window2 may have activated it)
        window1
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();

        // Verify window2 is not active (window1 should still be active)
        assert_eq!(
            cx.update(|cx| window2.is_active(cx)),
            Some(false),
            "Case 3: window2 should not be active before quit"
        );

        // Dispatch quit from window1 (window2 has the dirty item)
        cx.dispatch_action(*window1, Quit);
        cx.run_until_parked();

        // Verify window2 is now active (quit handler activated it to show dirty item)
        assert_eq!(
            cx.update(|cx| window2.is_active(cx)),
            Some(true),
            "Case 3: window2 should be activated when it has dirty item"
        );

        assert!(
            cx.has_pending_prompt(),
            "Case 3: Should prompt to save dirty item in non-active window"
        );

        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();

        assert_eq!(
            cx.windows().len(),
            1,
            "Case 3: The clean window should close when quit is cancelled in another window"
        );
        assert_eq!(
            window1.update(cx, |_, _, _| ()).is_ok(),
            false,
            "Case 3: The clean window should have been closed"
        );
        assert_eq!(
            window2.update(cx, |_, _, _| ()).is_ok(),
            true,
            "Case 3: The window with the cancelled prompt should stay open"
        );
    }

    #[gpui::test]
    async fn test_reload_checks_all_workspaces_for_dirty_items(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        cx.update(init);

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "dir1": {
                        "a.txt": "content a"
                    },
                    "dir2": {
                        "b.txt": "content b"
                    }
                }),
            )
            .await;

        let project1 = Project::test(app_state.fs.clone(), [path!("/dir1").as_ref()], cx).await;
        let window = cx.add_window({
            let project = project1.clone();
            |window, cx| MultiWorkspace::test_new(project, window, cx)
        });
        window
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.open_sidebar(cx);
            })
            .unwrap();
        cx.run_until_parked();

        let project2 = Project::test(app_state.fs.clone(), [path!("/dir2").as_ref()], cx).await;
        let workspace1 = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let workspace2 = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project2.clone(), window, cx)
            })
            .unwrap();

        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(workspace2.clone(), None, window, cx);
                multi_workspace.activate(workspace1.clone(), None, window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        let worktree2_id = project2.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        let editor2 = window
            .update(cx, |_, window, cx| {
                workspace2.update(cx, |workspace, cx| {
                    workspace.open_path((worktree2_id, rel_path("b.txt")), None, true, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();

        window
            .update(cx, |_, window, cx| {
                editor2.update(cx, |editor, cx| {
                    editor.insert("dirty in non-active workspace", window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();

        window
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(multi_workspace.workspace(), &workspace1);
            })
            .unwrap();

        let mut will_restart = cx.expect_restart();

        cx.dispatch_action(*window, workspace::Reload);
        cx.run_until_parked();

        window
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(
                    multi_workspace.workspace(),
                    &workspace2,
                    "Non-active workspace should be activated when it has a dirty item"
                );
            })
            .unwrap();

        assert!(
            cx.has_pending_prompt(),
            "Reload should prompt to save the dirty item in the non-active workspace"
        );

        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();

        assert_eq!(
            will_restart.try_recv(),
            Ok(None),
            "Cancelling the save prompt should abort the restart"
        );
        window
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(
                    multi_workspace.workspace(),
                    &workspace1,
                    "Cancelling reload should restore the originally focused workspace"
                );
            })
            .unwrap();

        cx.dispatch_action(*window, workspace::Reload);
        cx.run_until_parked();

        assert!(
            cx.has_pending_prompt(),
            "Reload should prompt again for the dirty item"
        );
        cx.simulate_prompt_answer("Don't Save");
        cx.run_until_parked();

        will_restart
            .await
            .expect("reload should restart the app after the dirty item is resolved");
    }

    #[gpui::test]
    async fn test_multi_workspace_session_restore(cx: &mut TestAppContext) {
        use collections::HashMap;
        use session::Session;
        use util::path_list::PathList;
        use workspace::{OpenMode, ProjectGroupKey, Workspace, WorkspaceId};

        let app_state = init_test(cx);

        let dir1 = path!("/dir1");
        let dir2 = path!("/dir2");
        let dir3 = path!("/dir3");

        let fs = app_state.fs.clone();
        let fake_fs = fs.as_fake();
        fake_fs.insert_tree(dir1, json!({})).await;
        fake_fs.insert_tree(dir2, json!({})).await;
        fake_fs.insert_tree(dir3, json!({})).await;

        let session_id = cx.read(|cx| app_state.session.read(cx).id().to_owned());

        // --- Create 3 workspaces in 2 windows ---
        //
        //   Window A: workspace for dir1, workspace for dir2
        //   Window B: workspace for dir3
        let workspace::OpenResult {
            window: window_a, ..
        } = cx
            .update(|cx| {
                Workspace::new_local(
                    vec![dir1.into()],
                    app_state.clone(),
                    None,
                    None,
                    None,
                    OpenMode::Activate,
                    cx,
                )
            })
            .await
            .expect("failed to open first workspace");

        window_a
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.open_sidebar(cx);
            })
            .unwrap();

        window_a
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.open_project(vec![dir2.into()], OpenMode::Activate, window, cx)
            })
            .unwrap()
            .await
            .expect("failed to open second workspace into window A");
        cx.run_until_parked();

        let workspace::OpenResult {
            window: window_b, ..
        } = cx
            .update(|cx| {
                Workspace::new_local(
                    vec![dir3.into()],
                    app_state.clone(),
                    None,
                    None,
                    None,
                    OpenMode::Activate,
                    cx,
                )
            })
            .await
            .expect("failed to open third workspace");

        window_b
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.open_sidebar(cx);
            })
            .unwrap();

        // Currently dir2 is active because it was added last.
        // So, switch window_a's active workspace to dir1 (index 0).
        // This sets up a non-trivial assertion: after restore, dir1 should
        // still be active rather than whichever workspace happened to restore last.
        window_a
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspaces().next().unwrap().clone();
                multi_workspace.activate(workspace, None, window, cx);
            })
            .unwrap();

        cx.run_until_parked();
        flush_workspace_serialization(&window_a, cx).await;
        flush_workspace_serialization(&window_b, cx).await;
        cx.run_until_parked();

        // Verify all workspaces retained their session_ids.
        let db = cx.update(|cx| workspace::WorkspaceDb::global(cx));
        let locations =
            workspace::last_session_workspace_locations(&db, &session_id, None, fs.as_ref())
                .await
                .expect("expected session workspace locations");
        assert_eq!(
            locations.len(),
            3,
            "all 3 workspaces should have session_ids in the DB"
        );

        // Close the original windows.
        window_a
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        window_b
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();

        // Simulate a new session launch: replace the session so that
        // `last_session_id()` returns the ID used during workspace creation.
        // `restore_on_startup` defaults to `LastSession`, which is what we need.
        cx.update(|cx| {
            app_state.session.update(cx, |app_session, _cx| {
                app_session
                    .replace_session_for_test(Session::test_with_old_session(session_id.clone()));
            });
        });

        // --- Read back from DB and verify grouping ---
        let locations =
            workspace::last_session_workspace_locations(&db, &session_id, None, fs.as_ref())
                .await
                .expect("expected session workspace locations");

        assert_eq!(locations.len(), 3, "expected 3 session workspaces");

        let mut groups_by_window: HashMap<gpui::WindowId, Vec<WorkspaceId>> = HashMap::default();
        for session_workspace in &locations {
            if let Some(window_id) = session_workspace.window_id {
                groups_by_window
                    .entry(window_id)
                    .or_default()
                    .push(session_workspace.workspace_id);
            }
        }
        assert_eq!(
            groups_by_window.len(),
            2,
            "expected 2 window groups, got {groups_by_window:?}"
        );
        assert!(
            groups_by_window.values().any(|g| g.len() == 2),
            "expected one group with 2 workspaces"
        );
        assert!(
            groups_by_window.values().any(|g| g.len() == 1),
            "expected one group with 1 workspace"
        );

        let mut async_cx = cx.to_async();
        crate::restore_or_create_workspace(app_state.clone(), &mut async_cx)
            .await
            .expect("failed to restore workspaces");
        cx.run_until_parked();

        // --- Verify the restored windows ---
        let restored_windows: Vec<WindowHandle<MultiWorkspace>> = cx.read(|cx| {
            cx.windows()
                .into_iter()
                .filter_map(|window| window.downcast::<MultiWorkspace>())
                .collect()
        });
        assert_eq!(restored_windows.len(), 2,);

        // Identify restored windows by their active workspace root paths.
        let (restored_a, restored_b) = {
            let (mut with_dir1, mut with_dir3) = (None, None);
            for window in &restored_windows {
                let active_paths = window
                    .read_with(cx, |mw, cx| mw.workspace().read(cx).root_paths(cx))
                    .unwrap();
                if active_paths.iter().any(|p| p.as_ref() == Path::new(dir1)) {
                    with_dir1 = Some(window);
                } else {
                    with_dir3 = Some(window);
                }
            }
            (
                with_dir1.expect("expected a window with dir1 active"),
                with_dir3.expect("expected a window with dir3 active"),
            )
        };

        // Window A (dir1+dir2): 1 workspace restored, but 2 project group keys.
        restored_a
            .read_with(cx, |mw, _| {
                assert_eq!(
                    mw.project_group_keys(),
                    vec![
                        ProjectGroupKey::new(None, PathList::new(&[dir2])),
                        ProjectGroupKey::new(None, PathList::new(&[dir1])),
                    ]
                );
                assert_eq!(mw.workspaces().count(), 1);
            })
            .unwrap();

        // Window B (dir3): 1 workspace, 1 project group key.
        restored_b
            .read_with(cx, |mw, _| {
                assert_eq!(
                    mw.project_group_keys(),
                    vec![ProjectGroupKey::new(None, PathList::new(&[dir3]))]
                );
                assert_eq!(mw.workspaces().count(), 1);
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_quit_preserves_focused_workspace_for_restore(cx: &mut TestAppContext) {
        use session::Session;
        use workspace::{OpenMode, Workspace};

        let app_state = init_test(cx);
        cx.update(init);

        let dir1 = path!("/dir1");
        let dir2 = path!("/dir2");

        let fs = app_state.fs.clone();
        let fake_fs = fs.as_fake();
        fake_fs.insert_tree(dir1, json!({})).await;
        fake_fs.insert_tree(dir2, json!({})).await;

        let session_id = cx.read(|cx| app_state.session.read(cx).id().to_owned());

        // Window with two retained workspaces: dir1 added first, dir2 second.
        let workspace::OpenResult { window, .. } = cx
            .update(|cx| {
                Workspace::new_local(
                    vec![dir1.into()],
                    app_state.clone(),
                    None,
                    None,
                    None,
                    OpenMode::Activate,
                    cx,
                )
            })
            .await
            .expect("failed to open first workspace");

        window
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.open_sidebar(cx);
            })
            .unwrap();

        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.open_project(vec![dir2.into()], OpenMode::Activate, window, cx)
            })
            .unwrap()
            .await
            .expect("failed to open second workspace");
        cx.run_until_parked();

        // Focus dir1 (the first workspace). dir2 was activated last when it was
        // opened and is iterated last by the quit-time close-prompt loop, so
        // without the fix the persisted active workspace gets clobbered to dir2.
        window
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspaces().next().unwrap().clone();
                multi_workspace.activate(workspace, None, window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        window
            .read_with(cx, |mw, cx| {
                assert!(
                    mw.workspace()
                        .read(cx)
                        .root_paths(cx)
                        .iter()
                        .any(|p| p.as_ref() == Path::new(dir1)),
                    "dir1 should be the focused workspace before quitting"
                );
            })
            .unwrap();

        // Quit. With no dirty items there are no save prompts, so the quit flow
        // runs the prepare_to_close loop and then flushes serialization. cx.quit() is
        // a no-op in tests, so the window stays around for inspection.
        cx.dispatch_action(*window, Quit);
        cx.run_until_parked();

        window
            .read_with(cx, |mw, cx| {
                let active = mw.workspace().read(cx).root_paths(cx);
                assert!(
                    active.iter().any(|p| p.as_ref() == Path::new(dir1)),
                    "quitting must not change which workspace is focused"
                );
                assert!(
                    !active.iter().any(|p| p.as_ref() == Path::new(dir2)),
                    "dir2 must not become the focused workspace after quitting"
                );
            })
            .unwrap();

        // Simulate a fresh launch and verify dir1 is restored as the active
        // workspace rather than dir2 (or an empty window).
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            app_state.session.update(cx, |app_session, _cx| {
                app_session
                    .replace_session_for_test(Session::test_with_old_session(session_id.clone()));
            });
        });

        let mut async_cx = cx.to_async();
        crate::restore_or_create_workspace(app_state.clone(), &mut async_cx)
            .await
            .expect("failed to restore workspaces");
        cx.run_until_parked();

        let restored_windows: Vec<WindowHandle<MultiWorkspace>> = cx.read(|cx| {
            cx.windows()
                .into_iter()
                .filter_map(|window| window.downcast::<MultiWorkspace>())
                .collect()
        });
        assert_eq!(restored_windows.len(), 1);

        restored_windows[0]
            .read_with(cx, |mw, cx| {
                let active = mw.workspace().read(cx).root_paths(cx);
                assert!(
                    active.iter().any(|p| p.as_ref() == Path::new(dir1)),
                    "the focused workspace (dir1) must be restored as active"
                );
                assert!(
                    !active.iter().any(|p| p.as_ref() == Path::new(dir2)),
                    "dir2 must not be restored as the active workspace"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_reload_restores_project_windows_and_tabs(cx: &mut TestAppContext) {
        use session::Session;

        let app_state = init_test(cx);
        cx.update(init);

        let first_dir = format!("reload-restore-{}", uuid::Uuid::new_v4());
        let second_dir = format!("reload-restore-{}", uuid::Uuid::new_v4());
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    first_dir.clone(): {
                        "a.txt": "a",
                        "b.txt": "b"
                    },
                    second_dir.clone(): {
                        "c.txt": "c",
                        "d.txt": "d"
                    }
                }),
            )
            .await;
        let mut first_dir = PathBuf::from(path!("/")).join(first_dir);
        let mut second_dir = PathBuf::from(path!("/")).join(second_dir);
        if second_dir < first_dir {
            std::mem::swap(&mut first_dir, &mut second_dir);
        }

        let session_id = cx.read(|cx| app_state.session.read(cx).id().to_owned());
        let first_window = open_test_project_window_with_tabs(
            &app_state,
            &first_dir,
            &[rel_path("a.txt"), rel_path("b.txt")],
            cx,
        )
        .await;
        let second_window = open_test_project_window_with_tabs(
            &app_state,
            &second_dir,
            &[rel_path("c.txt"), rel_path("d.txt")],
            cx,
        )
        .await;

        let restart = cx.expect_restart();
        cx.update(workspace::reload);
        let (restart_path, restart_arguments) = restart.await.expect("restart was not requested");
        assert_eq!(restart_path, None);
        assert!(restart_arguments.is_empty());

        let database = cx.update(|cx| workspace::WorkspaceDb::global(cx));
        let locations = workspace::last_session_workspace_locations(
            &database,
            &session_id,
            None,
            app_state.fs.as_ref(),
        )
        .await
        .expect("failed to read session workspaces");
        assert_eq!(locations.len(), 2);

        for window in [first_window, second_window] {
            window
                .update(cx, |_, window, _| window.remove_window())
                .expect("workspace window was closed");
        }
        cx.run_until_parked();

        cx.update(|cx| {
            app_state.session.update(cx, |app_session, _cx| {
                app_session
                    .replace_session_for_test(Session::test_with_old_session(session_id.clone()));
            });
        });

        let mut async_cx = cx.to_async();
        crate::restore_or_create_workspace(app_state.clone(), &mut async_cx)
            .await
            .expect("failed to restore workspaces");
        cx.run_until_parked();

        let mut restored_tabs = cx.read(|cx| {
            cx.windows()
                .into_iter()
                .filter_map(|window| window.downcast::<MultiWorkspace>())
                .map(|window| {
                    window
                        .read_with(cx, |multi_workspace, cx| {
                            let workspace = multi_workspace.workspace().read(cx);
                            let root_path = workspace
                                .root_paths(cx)
                                .into_iter()
                                .next()
                                .expect("restored project should have a root path")
                                .as_ref()
                                .to_path_buf();
                            let tab_paths = workspace
                                .active_pane()
                                .read(cx)
                                .items()
                                .map(|item| {
                                    item.project_path(cx)
                                        .expect("restored tab should have a project path")
                                        .path
                                })
                                .collect::<Vec<_>>();
                            (root_path, tab_paths)
                        })
                        .expect("restored workspace window was closed")
                })
                .collect::<Vec<_>>()
        });
        restored_tabs.sort_by(|left, right| left.0.cmp(&right.0));

        assert_eq!(
            restored_tabs,
            vec![
                (
                    first_dir,
                    vec![rel_path("a.txt").into(), rel_path("b.txt").into()]
                ),
                (
                    second_dir,
                    vec![rel_path("c.txt").into(), rel_path("d.txt").into()]
                ),
            ]
        );
    }

    #[gpui::test]
    async fn test_restored_project_groups_survive_workspace_key_change(cx: &mut TestAppContext) {
        use session::Session;
        use util::path_list::PathList;
        use workspace::{OpenMode, ProjectGroupKey};

        let app_state = init_test(cx);

        let fs = app_state.fs.clone();
        let fake_fs = fs.as_fake();
        fake_fs
            .insert_tree(path!("/root_a"), json!({ "file.txt": "" }))
            .await;
        fake_fs
            .insert_tree(path!("/root_b"), json!({ "file.txt": "" }))
            .await;
        fake_fs
            .insert_tree(path!("/root_c"), json!({ "file.txt": "" }))
            .await;
        fake_fs
            .insert_tree(path!("/root_d"), json!({ "other.txt": "" }))
            .await;

        let session_id = cx.read(|cx| app_state.session.read(cx).id().to_owned());

        // --- Phase 1: Build a multi-workspace with 3 project groups ---

        let workspace::OpenResult { window, .. } = cx
            .update(|cx| {
                workspace::Workspace::new_local(
                    vec![path!("/root_a").into()],
                    app_state.clone(),
                    None,
                    None,
                    None,
                    OpenMode::Activate,
                    cx,
                )
            })
            .await
            .expect("failed to open workspace");

        window.update(cx, |mw, _, cx| mw.open_sidebar(cx)).unwrap();

        window
            .update(cx, |mw, window, cx| {
                mw.open_project(vec![path!("/root_b").into()], OpenMode::Add, window, cx)
            })
            .unwrap()
            .await
            .expect("failed to add root_b");

        window
            .update(cx, |mw, window, cx| {
                mw.open_project(vec![path!("/root_c").into()], OpenMode::Add, window, cx)
            })
            .unwrap()
            .await
            .expect("failed to add root_c");
        cx.run_until_parked();

        let key_b = ProjectGroupKey::new(None, PathList::new(&[path!("/root_b")]));
        let key_c = ProjectGroupKey::new(None, PathList::new(&[path!("/root_c")]));

        // Make root_a the active workspace so it's the one eagerly restored.
        window
            .update(cx, |mw, window, cx| {
                let workspace_a = mw
                    .workspaces()
                    .find(|ws| {
                        ws.read(cx)
                            .root_paths(cx)
                            .iter()
                            .any(|p| p.as_ref() == Path::new(path!("/root_a")))
                    })
                    .expect("workspace_a should exist")
                    .clone();
                mw.activate(workspace_a, None, window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        // --- Phase 2: Serialize, close, and restore ---

        flush_workspace_serialization(&window, cx).await;
        cx.run_until_parked();

        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            app_state.session.update(cx, |app_session, _cx| {
                app_session
                    .replace_session_for_test(Session::test_with_old_session(session_id.clone()));
            });
        });

        let mut async_cx = cx.to_async();
        crate::restore_or_create_workspace(app_state.clone(), &mut async_cx)
            .await
            .expect("failed to restore workspace");
        cx.run_until_parked();

        let restored_windows: Vec<WindowHandle<MultiWorkspace>> = cx.read(|cx| {
            cx.windows()
                .into_iter()
                .filter_map(|w| w.downcast::<MultiWorkspace>())
                .collect()
        });
        assert_eq!(restored_windows.len(), 1);
        let restored = &restored_windows[0];

        // Verify the restored window has all 3 project groups.
        restored
            .read_with(cx, |mw, _cx| {
                let keys = mw.project_group_keys();
                assert_eq!(
                    keys.len(),
                    3,
                    "restored window should have 3 groups; got {keys:?}"
                );
                assert!(keys.contains(&key_b), "should contain key_b");
                assert!(keys.contains(&key_c), "should contain key_c");
            })
            .unwrap();

        // --- Phase 3: Trigger a workspace key change and verify survival ---

        let active_project = restored
            .read_with(cx, |mw, cx| mw.workspace().read(cx).project().clone())
            .unwrap();

        active_project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/root_d"), true, cx)
            })
            .await
            .expect("adding worktree should succeed");
        cx.run_until_parked();

        restored
            .read_with(cx, |mw, _cx| {
                let keys = mw.project_group_keys();
                assert!(
                    keys.contains(&key_b),
                    "restored group key_b should survive a workspace key change; got {keys:?}"
                );
                assert!(
                    keys.contains(&key_c),
                    "restored group key_c should survive a workspace key change; got {keys:?}"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_close_project_removes_project_group(cx: &mut TestAppContext) {
        use util::path_list::PathList;
        use workspace::{OpenMode, ProjectGroupKey};

        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/my-project"), json!({}))
            .await;

        let workspace::OpenResult { window, .. } = cx
            .update(|cx| {
                workspace::Workspace::new_local(
                    vec![path!("/my-project").into()],
                    app_state.clone(),
                    None,
                    None,
                    None,
                    OpenMode::Activate,
                    cx,
                )
            })
            .await
            .unwrap();

        window.update(cx, |mw, _, cx| mw.open_sidebar(cx)).unwrap();
        cx.background_executor.run_until_parked();

        let project_key = ProjectGroupKey::new(None, PathList::new(&[path!("/my-project")]));
        let keys = window
            .read_with(cx, |mw, _| mw.project_group_keys())
            .unwrap();
        assert_eq!(
            keys,
            vec![project_key],
            "project group should exist before CloseProject: {keys:?}"
        );

        cx.dispatch_action(window.into(), CloseProject);

        let keys = window
            .read_with(cx, |mw, _| mw.project_group_keys())
            .unwrap();
        assert!(
            keys.is_empty(),
            "project group should be removed after CloseProject: {keys:?}"
        );
    }

    #[gpui::test]
    async fn test_close_project_switches_to_neighbor_in_multi_project(cx: &mut TestAppContext) {
        use workspace::OpenMode;

        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project-a"), json!({}))
            .await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project-b"), json!({}))
            .await;

        let workspace::OpenResult {
            window,
            workspace: workspace_a,
            ..
        } = cx
            .update(|cx| {
                workspace::Workspace::new_local(
                    vec![path!("/project-a").into()],
                    app_state.clone(),
                    None,
                    None,
                    None,
                    OpenMode::Activate,
                    cx,
                )
            })
            .await
            .unwrap();

        let project_b = Project::test(app_state.fs.clone(), [Path::new("/project-b")], cx).await;

        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b, window, cx);
            })
            .unwrap();
        cx.background_executor.run_until_parked();

        // Reactivate workspace A so we close it via CloseProject.
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(workspace_a, None, window, cx);
            })
            .unwrap();
        cx.background_executor.run_until_parked();

        let keys_before = window
            .read_with(cx, |multi_workspace, _| {
                multi_workspace.project_group_keys()
            })
            .unwrap();
        assert_eq!(
            keys_before.len(),
            2,
            "should have 2 project groups before CloseProject: {keys_before:?}"
        );

        cx.dispatch_action(window.into(), CloseProject);
        cx.background_executor.run_until_parked();

        let keys_after = window
            .read_with(cx, |multi_workspace, _| {
                multi_workspace.project_group_keys()
            })
            .unwrap();
        assert_eq!(
            keys_after.len(),
            1,
            "one project group should remain after CloseProject: {keys_after:?}"
        );

        let active_paths = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace().read(cx).root_paths(cx)
            })
            .unwrap();
        assert!(
            !active_paths.is_empty(),
            "active workspace should contain the remaining project, not be empty: {active_paths:?}"
        );
    }

    async fn open_test_project_window_with_tabs(
        app_state: &Arc<AppState>,
        root_path: &Path,
        tab_paths: &[&RelPath],
        cx: &mut TestAppContext,
    ) -> WindowHandle<MultiWorkspace> {
        let workspace::OpenResult { window, .. } = cx
            .update(|cx| {
                Workspace::new_local(
                    vec![root_path.into()],
                    app_state.clone(),
                    None,
                    None,
                    None,
                    workspace::OpenMode::Activate,
                    cx,
                )
            })
            .await
            .expect("failed to open project workspace");

        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("workspace window was closed");
        let worktree_id = workspace.read_with(cx, |workspace, cx| {
            workspace
                .project()
                .read(cx)
                .worktrees(cx)
                .next()
                .expect("project should have a worktree")
                .read(cx)
                .id()
        });

        for tab_path in tab_paths {
            window
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        workspace.open_path((worktree_id, *tab_path), None, true, window, cx)
                    })
                })
                .expect("workspace window was closed")
                .await
                .expect("failed to open project tab");
        }

        window
    }

    #[gpui::test]
    fn test_reload_keymaps_rebuilds_menus(cx: &mut TestAppContext) {
        init_keymap_test(cx);

        cx.update(|cx| reload_keymaps(cx, Vec::new()));
        cx.update(|cx| {
            assert!(
                has_view_item(cx, "Agent Panel"),
                "expected Agent Panel in the View menu when AI is enabled"
            );
            assert!(
                has_view_item(cx, "Diagnostics"),
                "expected Diagnostics to be in View menu"
            );
        });

        cx.update(|cx| {
            SettingsStore::update_global(cx, |settings_store, cx| {
                settings_store.update_user_settings(cx, |settings| {
                    settings.project.disable_ai = Some(SaturatingBool(true))
                });
            })
        });
        cx.update(|cx| {
            reload_keymaps(cx, Vec::new());
        });
        cx.update(|cx| {
            assert!(
                !has_view_item(cx, "Agent Panel"),
                "expected Agent Panel to be removed from the View menu after disabling AI"
            );
            assert!(
                has_view_item(cx, "Diagnostics"),
                "expected Diagnostics to remain in the View menu"
            );
        });

        cx.update(|cx| {
            SettingsStore::update_global(cx, |settings_store, cx| {
                settings_store.update_user_settings(cx, |settings| {
                    settings.project.disable_ai = Some(SaturatingBool(false));
                });
            });
        });
        cx.update(|cx| reload_keymaps(cx, Vec::new()));
        cx.update(|cx| {
            assert!(
                has_view_item(cx, "Agent Panel"),
                "expected Agent Panel back in the View menu after re-enabling AI"
            );
            assert!(
                has_view_item(cx, "Diagnostics"),
                "expected Diagnostics to remain in the View menu"
            );
        });
    }

    #[gpui::test]
    async fn test_disable_ai_menu_update_with_malformed_keymap(cx: &mut TestAppContext) {
        let executor = cx.executor();
        let app_state = init_keymap_test(cx);
        cx.update(|cx| reload_keymaps(cx, Vec::new()));
        cx.update(|cx| {
            assert!(
                has_view_item(cx, "Agent Panel"),
                "expected Agent Panel before disabling AI"
            );
            assert!(
                has_view_item(cx, "Diagnostics"),
                "expected Diagnostics in the View menu"
            );
        });

        app_state
            .fs
            .save(
                "/keymap.json".as_ref(),
                &r#"!@!@this is not valid json"#.into(),
                Default::default(),
            )
            .await
            .expect("failed to save malformed keymap.json to the fake fs");
        executor.run_until_parked();

        cx.update(|cx| {
            let (keymap_rx, keymap_watcher) = watch_config_file(
                &executor,
                app_state.fs.clone(),
                PathBuf::from("/keymap.json"),
            );
            watch_settings_files(app_state.fs.clone(), cx);
            handle_keymap_file_changes(keymap_rx, keymap_watcher, cx);
        });
        executor.run_until_parked();

        app_state
            .fs
            .save(
                paths::settings_file(),
                &r#"{"disable_ai": true}"#.into(),
                Default::default(),
            )
            .await
            .expect("failed to save disable_ai=true to the fake settings file");
        executor.advance_clock(Duration::from_secs(2));
        executor.run_until_parked();

        cx.update(|cx| {
            assert!(
                !has_view_item(cx, "Agent Panel"),
                "expected Agent Panel removed even though the keymap file is malformed"
            );
            assert!(
                has_view_item(cx, "Diagnostics"),
                "expected Diagnostics to remain in the View menu"
            );
        });

        app_state
            .fs
            .save(
                paths::settings_file(),
                &r#"{"disable_ai": false}"#.into(),
                Default::default(),
            )
            .await
            .expect("failed to save disable_ai=false to the fake settings file");
        executor.run_until_parked();

        cx.update(|cx| {
            assert!(
                has_view_item(cx, "Agent Panel"),
                "expected Agent Panel added back even though the keymap file is malformed"
            );
            assert!(
                has_view_item(cx, "Diagnostics"),
                "expected Diagnostics to remain in the View menu"
            );
        });
    }

    fn set_on_new_window(on_new_window: Option<settings::OnNewWindow>, cx: &mut TestAppContext) {
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.on_new_window = on_new_window;
                });
            });
        });
    }

    async fn open_test_workspace_paths(
        paths: Vec<PathBuf>,
        app_state: Arc<AppState>,
        cx: &mut TestAppContext,
    ) -> workspace::OpenResult {
        let result = cx
            .update(|cx| {
                open_paths(
                    &paths,
                    app_state,
                    OpenOptions {
                        workspace_matching: workspace::WorkspaceMatching::None,
                        ..OpenOptions::default()
                    },
                    cx,
                )
            })
            .await
            .expect("open workspace paths");
        cx.run_until_parked();
        result
    }

    fn assert_workspace_item_paths(
        workspace: &Entity<Workspace>,
        expected_paths: &[PathBuf],
        cx: &TestAppContext,
    ) {
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.open_item_abs_paths(cx), expected_paths);
            assert_eq!(workspace.items(cx).count(), expected_paths.len());
            let active_path = workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
                .and_then(|path| workspace.project().read(cx).absolute_path(&path, cx));
            assert_eq!(active_path.as_ref(), expected_paths.last());
        });
    }

    async fn init_startup_test(cx: &mut TestAppContext) -> Arc<AppState> {
        let app_state = init_test(cx);
        cx.update(|cx| db::kvp::KeyValueStore::global(cx))
            .write_kvp(onboarding::FIRST_OPEN.to_owned(), "false".to_owned())
            .await
            .unwrap();
        app_state
    }

    async fn restart_startup_test_session(app_state: &Arc<AppState>, cx: &mut TestAppContext) {
        restart_startup_test_session_with_window_order(app_state, None, cx).await;
    }

    async fn restart_startup_test_session_with_window_order(
        app_state: &Arc<AppState>,
        old_window_order: Option<Vec<gpui::WindowId>>,
        cx: &mut TestAppContext,
    ) {
        use session::Session;

        let session_id = cx.read(|cx| app_state.session.read(cx).id().to_owned());
        for window in cx.windows() {
            let window = window.downcast::<MultiWorkspace>().unwrap();
            flush_workspace_serialization(&window, cx).await;
            VisualTestContext::from_window(window.into(), cx).deactivate_window();
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
        }
        cx.run_until_parked();
        assert_eq!(cx.read(|cx| cx.active_window()), None);
        cx.update(|cx| {
            app_state.session.update(cx, |session, _| {
                let new_session = match old_window_order {
                    Some(window_order) => {
                        Session::test_with_old_session_and_window_ids(session_id, window_order)
                    }
                    None => Session::test_with_old_session(session_id),
                };
                session.replace_session_for_test(new_session);
            });
        });
    }

    async fn add_unsaved_buffer(
        window: WindowHandle<MultiWorkspace>,
        text: &str,
        cx: &mut TestAppContext,
    ) {
        let editor = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    Editor::new_in_workspace(workspace, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap();
        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| editor.insert(text, window, cx));
            })
            .unwrap();
        cx.run_until_parked();
    }

    async fn save_project_and_other_session(cx: &mut TestAppContext) -> Arc<AppState> {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "other": { "note.txt": "note" },
                    "project": { "file.txt": "project file" },
                    "new": { "readme.txt": "readme" },
                    "outside.txt": "outside",
                }),
            )
            .await;
        open_test_workspace_paths(vec![PathBuf::from(path!("/other"))], app_state.clone(), cx)
            .await;
        let project_window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(project_window, "project draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;
        app_state
    }

    async fn save_session_without_folders(cx: &mut TestAppContext) -> Arc<AppState> {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/"), json!({ "outside.txt": "outside" }))
            .await;
        cx.update(|cx| {
            workspace::open_new(
                Default::default(),
                app_state.clone(),
                cx,
                |workspace, window, cx| {
                    Editor::new_file(workspace, &Default::default(), window, cx);
                },
            )
        })
        .await
        .unwrap();
        let window = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace
                    .active_item_as::<Editor>(cx)
                    .unwrap()
                    .update(cx, |editor, cx| editor.insert("UNSAVED", window, cx));
            })
            .unwrap();
        cx.run_until_parked();
        restart_startup_test_session(&app_state, cx).await;
        app_state
    }

    async fn open_on_startup(
        request: OpenRequest,
        app_state: &Arc<AppState>,
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            crate::open_startup_request(request, app_state.clone(), futures::future::pending(), cx)
        })
        .await;
        cx.run_until_parked();
    }

    fn startup_windows(cx: &TestAppContext) -> Vec<(Vec<PathBuf>, Vec<(String, bool)>)> {
        let mut windows = cx
            .windows()
            .into_iter()
            .map(|window| window_contents(window, cx))
            .collect::<Vec<_>>();
        windows.sort();
        windows
    }

    fn window_contents(
        window: gpui::AnyWindowHandle,
        cx: &TestAppContext,
    ) -> (Vec<PathBuf>, Vec<(String, bool)>) {
        window
            .downcast::<MultiWorkspace>()
            .unwrap()
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                let roots = workspace
                    .root_paths(cx)
                    .iter()
                    .map(|path| path.to_path_buf())
                    .collect();
                let mut items = workspace
                    .items_of_type::<Editor>(cx)
                    .map(|editor| {
                        let editor = editor.read(cx);
                        (editor.text(cx), editor.is_dirty(cx))
                    })
                    .collect::<Vec<_>>();
                items.sort();
                (roots, items)
            })
            .unwrap()
    }

    fn active_window_roots(cx: &TestAppContext) -> Vec<PathBuf> {
        let active_window = cx.read(|cx| cx.active_window()).unwrap();
        window_contents(active_window, cx).0
    }

    fn cli_environment_of(root: &str, cx: &TestAppContext) -> Option<String> {
        cx.windows()
            .into_iter()
            .filter_map(|window| window.downcast::<MultiWorkspace>())
            .find_map(|window| {
                window
                    .read_with(cx, |multi_workspace, cx| {
                        let workspace = multi_workspace.workspace().read(cx);
                        (workspace
                            .root_paths(cx)
                            .first()
                            .map(|path| path.to_path_buf())
                            == Some(PathBuf::from(root)))
                        .then(|| {
                            workspace
                                .project()
                                .read(cx)
                                .environment()
                                .read(cx)
                                .inherited_cli_environment()
                                .and_then(|env| env.get("REVIEW_ENV").cloned())
                        })
                    })
                    .unwrap()
            })
            .unwrap()
    }

    struct IgnoredCliResponses;

    impl cli::CliResponseSink for IgnoredCliResponses {
        fn send(&self, _: cli::CliResponse) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn cli_request(
        paths: &[&str],
        open_behavior: cli::OpenBehavior,
    ) -> (OpenRequest, mpsc::UnboundedSender<cli::CliRequest>) {
        cli_connection(cli_open_request(paths, &[], open_behavior, None))
    }

    fn terminal_cli_request(
        paths: &[&str],
        open_behavior: cli::OpenBehavior,
    ) -> (OpenRequest, mpsc::UnboundedSender<cli::CliRequest>) {
        cli_connection(cli_open_request(
            paths,
            &[],
            open_behavior,
            Some(terminal_environment()),
        ))
    }

    fn terminal_environment() -> collections::HashMap<String, String> {
        collections::HashMap::from_iter([("REVIEW_ENV".to_owned(), "cli".to_owned())])
    }

    fn cli_open_request(
        paths: &[&str],
        urls: &[String],
        open_behavior: cli::OpenBehavior,
        env: Option<collections::HashMap<String, String>>,
    ) -> cli::CliRequest {
        cli::CliRequest::Open {
            paths: paths.iter().map(|path| path.to_string()).collect(),
            urls: urls.to_vec(),
            diff_paths: Vec::new(),
            diff_all: false,
            wsl: None,
            wait: false,
            open_behavior,
            env,
            user_data_dir: None,
            dev_container: false,
            cwd: None,
        }
    }

    fn cli_connection(
        request: cli::CliRequest,
    ) -> (OpenRequest, mpsc::UnboundedSender<cli::CliRequest>) {
        let (cli_requests, cli_receiver) = mpsc::unbounded();
        cli_requests.unbounded_send(request).unwrap();
        let request = OpenRequest {
            kind: Some(OpenRequestKind::CliConnection((
                cli_receiver,
                Box::new(IgnoredCliResponses),
            ))),
            ..OpenRequest::default()
        };
        (request, cli_requests)
    }

    fn project_window_with(items: &[(&str, bool)]) -> (Vec<PathBuf>, Vec<(String, bool)>) {
        let mut items = items
            .iter()
            .map(|(text, dirty)| (text.to_string(), *dirty))
            .collect::<Vec<_>>();
        items.sort();
        (vec![PathBuf::from(path!("/project"))], items)
    }

    fn other_window() -> (Vec<PathBuf>, Vec<(String, bool)>) {
        (vec![PathBuf::from(path!("/other"))], Vec::new())
    }

    #[gpui::test]
    async fn test_startup_file_request_opens_in_its_restored_project(cx: &mut TestAppContext) {
        let app_state = save_project_and_other_session(cx).await;
        let (request, _cli) =
            cli_request(&[path!("/project/file.txt")], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                other_window(),
                project_window_with(&[("project draft", true), ("project file", false)]),
            ]
        );
        assert_eq!(
            active_window_roots(cx),
            vec![PathBuf::from(path!("/project"))]
        );
        assert_eq!(cli_environment_of(path!("/project"), cx), None);
    }

    #[gpui::test]
    async fn test_startup_request_for_file_links_with_positions_puts_each_cursor_in_its_file(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/project"),
                json!({ "a.txt": "a1\na2\na3\n", "b.txt": "b1\nb2\nb3\n" }),
            )
            .await;
        open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await;
        restart_startup_test_session(&app_state, cx).await;

        let file_link = |path_with_position: &str| {
            format!("file://{}", urlencoding::encode(path_with_position))
        };
        let (request, _cli) = cli_connection(cli_open_request(
            &[],
            &[
                file_link(&format!("{}:3", path!("/project/b.txt"))),
                file_link(&format!("{}:2", path!("/project/a.txt"))),
            ],
            cli::OpenBehavior::Default,
            None,
        ));
        open_on_startup(request, &app_state, cx).await;

        let windows = cx.windows();
        assert_eq!(windows.len(), 1);
        let mut cursor_lines = windows[0]
            .downcast::<MultiWorkspace>()
            .unwrap()
            .update(cx, |multi_workspace, _, cx| {
                let editors = multi_workspace
                    .workspace()
                    .read(cx)
                    .items_of_type::<Editor>(cx)
                    .collect::<Vec<_>>();
                editors
                    .into_iter()
                    .map(|editor| {
                        editor.update(cx, |editor, cx| {
                            let cursor_row = editor
                                .selections
                                .newest_adjusted(&editor.display_snapshot(cx))
                                .head()
                                .row;
                            editor
                                .text(cx)
                                .lines()
                                .nth(cursor_row as usize)
                                .map(str::to_owned)
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap();
        cursor_lines.sort();
        assert_eq!(
            cursor_lines,
            vec![Some("a2".to_owned()), Some("b3".to_owned())]
        );
    }

    #[gpui::test]
    async fn test_startup_file_link_from_the_cli_opens_in_its_restored_project(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let (request, _cli) = cli_connection(cli_open_request(
            &[],
            &[project_file_link()],
            cli::OpenBehavior::Default,
            None,
        ));
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                other_window(),
                project_window_with(&[("project draft", true), ("project file", false)]),
            ]
        );
    }

    #[gpui::test]
    async fn test_startup_file_request_without_the_cli_opens_in_its_restored_project(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let request = OpenRequest {
            open_paths: vec![path!("/project/file.txt").to_owned()],
            ..OpenRequest::default()
        };
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                other_window(),
                project_window_with(&[("project draft", true), ("project file", false)]),
            ]
        );
    }

    #[gpui::test]
    async fn test_startup_file_request_joins_a_restored_window_without_folders(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_session_without_folders(cx).await;
        let (request, _cli) = cli_request(&[path!("/outside.txt")], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(
                Vec::new(),
                vec![("UNSAVED".to_owned(), true), ("outside".to_owned(), false)]
            )]
        );
    }

    #[gpui::test]
    async fn test_last_workspace_startup_file_request_preserves_untitled_buffer(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "folder": { "requested.txt": "requested file" } }),
            )
            .await;
        let window =
            open_test_workspace_paths(vec![PathBuf::from(path!("/folder"))], app_state.clone(), cx)
                .await
                .window;
        add_unsaved_buffer(window, "UNSAVED", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_request(
            &[path!("/folder/requested.txt")],
            cli::OpenBehavior::Default,
        );
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/folder"))],
                vec![
                    ("UNSAVED".to_owned(), true),
                    ("requested file".to_owned(), false)
                ],
            )]
        );
    }

    #[gpui::test]
    async fn test_last_workspace_startup_unrelated_file_preserves_saved_workspace(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "folder": { "note.txt": "saved" }, "outside.txt": "outside" }),
            )
            .await;
        let window =
            open_test_workspace_paths(vec![PathBuf::from(path!("/folder"))], app_state.clone(), cx)
                .await
                .window;
        add_unsaved_buffer(window, "draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) =
            cli_request(&[path!("/outside.txt")], cli::OpenBehavior::ExistingWindow);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/folder"))],
                vec![("draft".to_owned(), true), ("outside".to_owned(), false)],
            )]
        );
    }

    #[gpui::test]
    async fn test_last_workspace_existing_window_fallback_does_not_wait_for_unrelated_scan(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "saved": {
                        "note.txt": "saved",
                        "slow": { "child.txt": "slow subtree" }
                    },
                    "outside.txt": "outside"
                }),
            )
            .await;
        let saved_window =
            open_test_workspace_paths(vec![PathBuf::from(path!("/saved"))], app_state.clone(), cx)
                .await
                .window;
        add_unsaved_buffer(saved_window, "draft-survives-unrelated-scan", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let read_completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let read_completed_in_hook = read_completed.clone();
        let (read_started_sender, mut read_started_receiver) = futures::channel::oneshot::channel();
        let (release_read_sender, release_read_receiver) = futures::channel::oneshot::channel();
        app_state.fs.as_fake().before_read_dir(
            path!("/saved/slow"),
            async move {
                read_started_sender
                    .send(())
                    .expect("read-start receiver should remain alive");
                release_read_receiver
                    .await
                    .expect("the test should release the pending read");
                read_completed_in_hook.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            .boxed(),
        );

        let (request, _cli) =
            cli_request(&[path!("/outside.txt")], cli::OpenBehavior::ExistingWindow);
        let startup_task = cx.update(|cx| {
            crate::open_startup_request(request, app_state.clone(), futures::future::pending(), cx)
        });
        let mut read_started = false;
        let mut steps = 0;
        while !read_started
            || !startup_task.is_ready()
            || !startup_windows(cx)
                .iter()
                .any(|(_, items)| items.iter().any(|(text, _)| text == "outside"))
        {
            steps += 1;
            assert!(
                steps < 100_000,
                "startup did not complete while read_dir was held"
            );
            if !cx.executor().tick() {
                cx.executor().advance_clock(Duration::from_millis(1));
            }
            if !read_started {
                read_started = read_started_receiver
                    .try_recv()
                    .expect("the read-start signal should not be canceled")
                    .is_some();
            }
        }

        assert!(
            !read_completed.load(std::sync::atomic::Ordering::SeqCst),
            "the held /saved/slow read_dir should still be pending"
        );
        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/saved"))],
                vec![
                    ("draft-survives-unrelated-scan".to_owned(), true),
                    ("outside".to_owned(), false)
                ]
            )]
        );

        release_read_sender
            .send(())
            .expect("the pending read should still be waiting for release");
        while !read_completed.load(std::sync::atomic::Ordering::SeqCst) {
            steps += 1;
            assert!(steps < 200_000, "the released read_dir did not complete");
            if !cx.executor().tick() {
                cx.executor().advance_clock(Duration::from_millis(1));
            }
        }
        assert!(read_completed.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[gpui::test]
    async fn test_last_workspace_startup_missing_file_preserves_saved_workspace(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "folder": { "note.txt": "saved" }, "outside": {} }),
            )
            .await;
        let window =
            open_test_workspace_paths(vec![PathBuf::from(path!("/folder"))], app_state.clone(), cx)
                .await
                .window;
        add_unsaved_buffer(window, "draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_request(
            &[path!("/outside/new.txt")],
            cli::OpenBehavior::ExistingWindow,
        );
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/folder"))],
                vec![("".to_owned(), false), ("draft".to_owned(), true)],
            )]
        );
    }

    #[gpui::test]
    async fn test_last_workspace_startup_url_uses_configured_new_window_behavior(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                    settings.workspace.cli_default_open_behavior =
                        Some(settings::CliDefaultOpenBehavior::NewWindow);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "folder": { "note.txt": "saved" }, "outside.txt": "outside" }),
            )
            .await;
        let window =
            open_test_workspace_paths(vec![PathBuf::from(path!("/folder"))], app_state.clone(), cx)
                .await
                .window;
        add_unsaved_buffer(window, "draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let outside_url = url::Url::from_file_path(Path::new(path!("/outside.txt"))).unwrap();
        let (request, _cli) = cli_connection(cli_open_request(
            &[],
            &[outside_url.to_string()],
            cli::OpenBehavior::Default,
            None,
        ));
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/outside.txt"))],
                vec![("outside".to_owned(), false)],
            )]
        );
    }

    #[gpui::test]
    async fn test_last_workspace_startup_matching_file_uses_configured_new_window_behavior(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                    settings.workspace.cli_default_open_behavior =
                        Some(settings::CliDefaultOpenBehavior::NewWindow);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "folder": { "requested.txt": "requested" } }),
            )
            .await;
        let window =
            open_test_workspace_paths(vec![PathBuf::from(path!("/folder"))], app_state.clone(), cx)
                .await
                .window;
        add_unsaved_buffer(window, "draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_request(
            &[path!("/folder/requested.txt")],
            cli::OpenBehavior::Default,
        );
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/folder"))],
                vec![("draft".to_owned(), true), ("requested".to_owned(), false),],
            )]
        );
    }

    #[gpui::test]
    async fn test_last_workspace_startup_directory_does_not_match_exact_saved_workspace(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "folder": { "subdirectory": { "note.txt": "requested" } } }),
            )
            .await;
        open_test_workspace_paths(vec![PathBuf::from(path!("/folder"))], app_state.clone(), cx)
            .await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_request(
            &[path!("/folder/subdirectory")],
            cli::OpenBehavior::ExistingWindow,
        );
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/folder/subdirectory"))],
                Vec::new(),
            )]
        );
    }

    #[gpui::test]
    async fn test_last_workspace_startup_unrelated_directory_does_not_match_subdirectory_workspace(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "folder": { "saved.txt": "saved" },
                    "outside": { "requested.txt": "requested" },
                }),
            )
            .await;
        open_test_workspace_paths(vec![PathBuf::from(path!("/folder"))], app_state.clone(), cx)
            .await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_request(&[path!("/outside")], cli::OpenBehavior::Add);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(vec![PathBuf::from(path!("/outside"))], Vec::new())]
        );
    }

    #[gpui::test]
    async fn test_last_workspace_startup_diff_only_skips_unrelated_saved_workspace(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "folder": { "note.txt": "saved" }, "old.txt": "old", "new.txt": "new" }),
            )
            .await;
        open_test_workspace_paths(vec![PathBuf::from(path!("/folder"))], app_state.clone(), cx)
            .await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_connection(cli::CliRequest::Open {
            paths: Vec::new(),
            urls: Vec::new(),
            diff_paths: vec![[path!("/old.txt").to_owned(), path!("/new.txt").to_owned()]],
            diff_all: false,
            wsl: None,
            wait: false,
            open_behavior: cli::OpenBehavior::Default,
            env: None,
            user_data_dir: None,
            dev_container: false,
            cwd: None,
        });
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(startup_windows(cx).len(), 1);
        assert!(startup_windows(cx)[0].0.is_empty());
        let window = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        window
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                assert_eq!(
                    workspace
                        .items_of_type::<git_ui_core::file_diff_view::FileDiffView>(cx)
                        .count(),
                    1,
                    "the diff request should open one file diff view"
                );
                let diff_view = workspace
                    .active_item_as::<git_ui_core::file_diff_view::FileDiffView>(cx)
                    .expect("the requested diff view should be active");
                let diff_view = diff_view.read(cx);
                assert_eq!(
                    workspace
                        .active_item(cx)
                        .map(|item| item.tab_content_text(0, cx).to_string()),
                    Some("old.txt ↔ new.txt".to_owned())
                );
                assert_eq!(
                    diff_view
                        .active_project_path(cx)
                        .and_then(|path| workspace.project().read(cx).absolute_path(&path, cx)),
                    Some(PathBuf::from(path!("/new.txt")))
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_last_session_diff_only_restores_the_cwd_workspace_once(cx: &mut TestAppContext) {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "project": { "old.txt": "old", "new.txt": "new" },
                }),
            )
            .await;
        let window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(window, "draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_connection(cli::CliRequest::Open {
            paths: Vec::new(),
            urls: Vec::new(),
            diff_paths: vec![[
                path!("/project/old.txt").to_owned(),
                path!("/project/new.txt").to_owned(),
            ]],
            diff_all: false,
            wsl: None,
            wait: false,
            open_behavior: cli::OpenBehavior::Default,
            env: None,
            user_data_dir: None,
            dev_container: false,
            cwd: Some(PathBuf::from(path!("/project"))),
        });
        open_on_startup(request, &app_state, cx).await;

        let windows = startup_windows(cx);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].0, vec![PathBuf::from(path!("/project"))]);
        assert_eq!(
            windows[0]
                .1
                .iter()
                .filter(|(text, dirty)| text == "draft" && *dirty)
                .count(),
            1
        );
        let window = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        window
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                assert_eq!(
                    workspace
                        .items_of_type::<git_ui_core::file_diff_view::FileDiffView>(cx)
                        .count(),
                    1,
                    "the diff request should open one file diff view"
                );
                let diff_view = workspace
                    .active_item_as::<git_ui_core::file_diff_view::FileDiffView>(cx)
                    .expect("the requested diff view should be active");
                let diff_view = diff_view.read(cx);
                assert_eq!(
                    workspace
                        .active_item(cx)
                        .map(|item| item.tab_content_text(0, cx).to_string()),
                    Some("old.txt ↔ new.txt".to_owned())
                );
                assert_eq!(
                    diff_view
                        .active_project_path(cx)
                        .and_then(|path| workspace.project().read(cx).absolute_path(&path, cx)),
                    Some(PathBuf::from(path!("/project/new.txt")))
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_last_session_diff_only_with_existing_window_opens_cwd_as_its_own_workspace(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let (request, _cli) = cli_connection(cli::CliRequest::Open {
            paths: Vec::new(),
            urls: Vec::new(),
            diff_paths: vec![[
                path!("/project/file.txt").to_owned(),
                path!("/project/new.txt").to_owned(),
            ]],
            diff_all: false,
            wsl: None,
            wait: false,
            open_behavior: cli::OpenBehavior::ExistingWindow,
            env: None,
            user_data_dir: None,
            dev_container: false,
            cwd: Some(PathBuf::from(path!("/project"))),
        });
        open_on_startup(request, &app_state, cx).await;

        let windows = startup_windows(cx);
        assert_eq!(windows.len(), 2);
        assert!(
            windows
                .iter()
                .any(|(roots, _)| roots == &[PathBuf::from(path!("/other"))])
        );
        assert!(
            windows
                .iter()
                .any(|(roots, _)| roots == &[PathBuf::from(path!("/project"))])
        );
        assert!(windows.iter().all(|(roots, _)| !roots.is_empty()));
    }

    #[gpui::test]
    async fn test_last_session_always_new_diff_only_routes_to_saved_workspace(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "project": { "old.txt": "old", "new.txt": "new" } }),
            )
            .await;
        let window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(window, "draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_connection(cli::CliRequest::Open {
            paths: Vec::new(),
            urls: Vec::new(),
            diff_paths: vec![[
                path!("/project/old.txt").to_owned(),
                path!("/project/new.txt").to_owned(),
            ]],
            diff_all: false,
            wsl: None,
            wait: false,
            open_behavior: cli::OpenBehavior::AlwaysNew,
            env: None,
            user_data_dir: None,
            dev_container: false,
            cwd: Some(PathBuf::from(path!("/project"))),
        });
        open_on_startup(request, &app_state, cx).await;

        let windows = startup_windows(cx);
        assert_eq!(windows.len(), 1);
        assert!(
            windows
                .iter()
                .all(|(roots, _)| { roots == &[PathBuf::from(path!("/project"))] })
        );
        assert_eq!(
            windows[0]
                .1
                .iter()
                .filter(|(text, dirty)| text == "draft" && *dirty)
                .count(),
            1
        );
        let window = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        window
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                assert_eq!(
                    workspace
                        .items_of_type::<git_ui_core::file_diff_view::FileDiffView>(cx)
                        .count(),
                    1
                );
                assert_eq!(
                    workspace
                        .active_item(cx)
                        .map(|item| item.tab_content_text(0, cx).to_string()),
                    Some("old.txt ↔ new.txt".to_owned())
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_last_session_always_new_diff_only_without_exact_target_fails_safely(
        cx: &mut TestAppContext,
    ) {
        struct RecordingResponses(Arc<parking_lot::Mutex<Vec<cli::CliResponse>>>);

        impl cli::CliResponseSink for RecordingResponses {
            fn send(&self, response: cli::CliResponse) -> anyhow::Result<()> {
                self.0.lock().push(response);
                Ok(())
            }
        }

        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "project": { "before.txt": "before", "after.txt": "after" },
                    "other": { "note.txt": "other" },
                }),
            )
            .await;
        let project_window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(project_window, "project draft", cx).await;
        let other_window =
            open_test_workspace_paths(vec![PathBuf::from(path!("/other"))], app_state.clone(), cx)
                .await
                .window;
        add_unsaved_buffer(other_window, "other draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let saved_placements = cx
            .update(|cx| {
                let app_state = app_state.clone();
                cx.spawn(async move |cx| {
                    crate::restorable_workspace_locations(cx, &app_state).await
                })
            })
            .await
            .expect("the session workspace query should succeed")
            .expect("the saved session should have restorable placements");
        assert_eq!(
            saved_placements
                .iter()
                .map(|workspace| workspace.paths.paths().to_vec())
                .collect::<Vec<_>>(),
            vec![
                vec![PathBuf::from(path!("/project"))],
                vec![PathBuf::from(path!("/other"))],
            ]
        );

        let (cli_requests, cli_receiver) = mpsc::unbounded();
        cli_requests
            .unbounded_send(cli::CliRequest::Open {
                paths: Vec::new(),
                urls: Vec::new(),
                diff_paths: vec![[
                    path!("/project/before.txt").to_owned(),
                    path!("/project/after.txt").to_owned(),
                ]],
                diff_all: false,
                wsl: None,
                wait: false,
                open_behavior: cli::OpenBehavior::AlwaysNew,
                env: None,
                user_data_dir: None,
                dev_container: false,
                cwd: Some(PathBuf::from(path!("/missing"))),
            })
            .expect("the startup CLI request should be queued");
        let responses = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let request = OpenRequest {
            kind: Some(OpenRequestKind::CliConnection((
                cli_receiver,
                Box::new(RecordingResponses(responses.clone())),
            ))),
            ..OpenRequest::default()
        };
        open_on_startup(request, &app_state, cx).await;

        assert!(
            responses
                .lock()
                .iter()
                .any(|response| matches!(response, cli::CliResponse::Exit { status: 1 }))
        );

        let windows = startup_windows(cx);
        assert_eq!(windows.len(), 2);
        assert!(windows.iter().any(|(roots, items)| {
            roots == &[PathBuf::from(path!("/project"))]
                && items
                    .iter()
                    .any(|(text, dirty)| text == "project draft" && *dirty)
        }));
        assert!(windows.iter().any(|(roots, items)| {
            roots == &[PathBuf::from(path!("/other"))]
                && items
                    .iter()
                    .any(|(text, dirty)| text == "other draft" && *dirty)
        }));
        assert!(cx.windows().into_iter().all(|window| {
            window
                .downcast::<MultiWorkspace>()
                .unwrap()
                .read_with(cx, |multi_workspace, cx| {
                    multi_workspace
                        .workspace()
                        .read(cx)
                        .items_of_type::<git_ui_core::file_diff_view::FileDiffView>(cx)
                        .next()
                        .is_none()
                })
                .unwrap()
        }));
    }

    #[gpui::test]
    async fn test_last_session_diff_target_timeout_continues_the_same_restore(
        cx: &mut TestAppContext,
    ) {
        struct RecordingResponses(Arc<parking_lot::Mutex<Vec<cli::CliResponse>>>);

        impl cli::CliResponseSink for RecordingResponses {
            fn send(&self, response: cli::CliResponse) -> anyhow::Result<()> {
                self.0.lock().push(response);
                Ok(())
            }
        }

        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "project": {
                        "old.txt": "old",
                        "new.txt": "new",
                        "slow": { "child.txt": "slow subtree" },
                    },
                }),
            )
            .await;
        let project_window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(project_window, "candidate draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let candidate_opened = Rc::new(Cell::new(false));
        let candidate_opened_at_deadline = Rc::new(Cell::new(false));
        let _workspace_observer = cx.update(|cx| {
            let candidate_opened = candidate_opened.clone();
            cx.observe_new::<MultiWorkspace>(move |multi_workspace, _, cx| {
                if multi_workspace
                    .workspace()
                    .read(cx)
                    .root_paths(cx)
                    .iter()
                    .any(|root| root.as_ref() == Path::new(path!("/project")))
                {
                    candidate_opened.set(true);
                }
            })
        });
        let (read_started_sender, read_started_receiver) = futures::channel::oneshot::channel();
        let (release_read_sender, release_read_receiver) = futures::channel::oneshot::channel();
        let read_completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let read_completed_in_hook = read_completed.clone();
        app_state.fs.as_fake().before_read_dir(
            path!("/project/slow"),
            async move {
                read_started_sender
                    .send(())
                    .expect("the timeout waiter should still be alive");
                release_read_receiver
                    .await
                    .expect("the test should release the candidate scan");
                read_completed_in_hook.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            .boxed(),
        );

        let (cli_requests, cli_receiver) = mpsc::unbounded();
        cli_requests
            .unbounded_send(cli::CliRequest::Open {
                paths: Vec::new(),
                urls: Vec::new(),
                diff_paths: vec![[
                    path!("/project/old.txt").to_owned(),
                    path!("/project/new.txt").to_owned(),
                ]],
                diff_all: false,
                wsl: None,
                wait: false,
                open_behavior: cli::OpenBehavior::AlwaysNew,
                env: None,
                user_data_dir: None,
                dev_container: false,
                cwd: Some(PathBuf::from(path!("/project"))),
            })
            .expect("the startup CLI request should be queued");
        let responses = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let request = OpenRequest {
            kind: Some(OpenRequestKind::CliConnection((
                cli_receiver,
                Box::new(RecordingResponses(responses.clone())),
            ))),
            ..OpenRequest::default()
        };
        let startup_task = cx.update(|cx| {
            let candidate_opened = candidate_opened.clone();
            let candidate_opened_at_deadline = candidate_opened_at_deadline.clone();
            crate::open_startup_request(
                request,
                app_state.clone(),
                async move {
                    read_started_receiver
                        .await
                        .expect("the exact candidate should start restoring");
                    candidate_opened_at_deadline.set(candidate_opened.get());
                },
                cx,
            )
        });

        let mut steps = 0;
        while !responses
            .lock()
            .iter()
            .any(|response| matches!(response, cli::CliResponse::Exit { .. }))
        {
            steps += 1;
            assert!(steps < 100_000, "the startup CLI request did not finish");
            if !cx.executor().tick() {
                cx.executor().advance_clock(Duration::from_millis(1));
            }
        }
        assert!(candidate_opened_at_deadline.get());
        assert!(matches!(
            responses.lock().iter().find_map(|response| match response {
                cli::CliResponse::Exit { status } => Some(*status),
                _ => None,
            }),
            Some(1)
        ));
        assert!(
            cx.windows().into_iter().all(|window| window
                .downcast::<MultiWorkspace>()
                .unwrap()
                .read_with(cx, |multi_workspace, cx| {
                    multi_workspace
                        .workspace()
                        .read(cx)
                        .items_of_type::<git_ui_core::file_diff_view::FileDiffView>(cx)
                        .next()
                        .is_none()
                })
                .unwrap()),
            "the timed-out target must not receive the diff after the request fails"
        );

        release_read_sender
            .send(())
            .expect("the candidate scan should still be waiting");
        steps = 0;
        while !startup_task.is_ready() {
            steps += 1;
            assert!(steps < 200_000, "the candidate restore did not finish");
            if !cx.executor().tick() {
                cx.executor().advance_clock(Duration::from_millis(1));
            }
        }
        startup_task.await;
        assert!(read_completed.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/project"))],
                vec![("candidate draft".to_owned(), true)],
            )]
        );
    }

    #[gpui::test]
    async fn test_last_session_request_preparation_timeout_restores_after_candidate_failure(
        cx: &mut TestAppContext,
    ) {
        struct RecordingResponses(Arc<parking_lot::Mutex<Vec<cli::CliResponse>>>);

        impl cli::CliResponseSink for RecordingResponses {
            fn send(&self, response: cli::CliResponse) -> anyhow::Result<()> {
                self.0.lock().push(response);
                Ok(())
            }
        }

        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "before": { "note.txt": "before" },
                    "project": { "old.txt": "old", "new.txt": "new" },
                    "after": { "note.txt": "after" },
                }),
            )
            .await;
        let before_window =
            open_test_workspace_paths(vec![PathBuf::from(path!("/before"))], app_state.clone(), cx)
                .await
                .window;
        add_unsaved_buffer(before_window, "before draft", cx).await;
        let candidate_window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(candidate_window, "candidate draft", cx).await;
        let after_window =
            open_test_workspace_paths(vec![PathBuf::from(path!("/after"))], app_state.clone(), cx)
                .await
                .window;
        add_unsaved_buffer(after_window, "after draft", cx).await;
        let old_window_order = [path!("/after"), path!("/project"), path!("/before")]
            .into_iter()
            .map(|root| {
                cx.windows()
                    .into_iter()
                    .find(|window| {
                        window
                            .downcast::<MultiWorkspace>()
                            .expect("startup test windows should be workspaces")
                            .read_with(cx, |multi_workspace, cx| {
                                multi_workspace
                                    .workspace()
                                    .read(cx)
                                    .root_paths(cx)
                                    .iter()
                                    .any(|workspace_root| {
                                        workspace_root.as_ref() == Path::new(root)
                                    })
                            })
                            .expect("the saved workspace should remain open")
                    })
                    .expect("each requested window should be open before restart")
                    .window_id()
            })
            .collect();
        restart_startup_test_session_with_window_order(&app_state, Some(old_window_order), cx)
            .await;

        let restore_order = cx
            .update(|cx| {
                let app_state = app_state.clone();
                cx.spawn(async move |cx| {
                    crate::restorable_workspace_locations(cx, &app_state).await
                })
            })
            .await
            .expect("the session workspace query should succeed")
            .expect("the saved session should have restorable workspaces");
        assert_eq!(
            restore_order
                .iter()
                .map(|workspace| workspace.paths.paths().to_vec())
                .collect::<Vec<_>>(),
            vec![
                vec![PathBuf::from(path!("/before"))],
                vec![PathBuf::from(path!("/project"))],
                vec![PathBuf::from(path!("/after"))],
            ]
        );
        let candidate_workspace_id = restore_order[1].workspace_id;
        let _fail_candidate = crate::fail_workspace_restore_for_test(candidate_workspace_id);

        let preparation_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (release_preparation_sender, release_preparation_receiver) =
            futures::channel::oneshot::channel();
        let release_preparation_receiver =
            Arc::new(parking_lot::Mutex::new(Some(release_preparation_receiver)));
        let _preparation_hook = crate::set_requested_project_new_hook({
            let release_preparation_receiver = release_preparation_receiver.clone();
            let preparation_started = preparation_started.clone();
            move || {
                let release_preparation_receiver = release_preparation_receiver
                    .lock()
                    .take()
                    .expect("request preparation hook should run once");
                let preparation_started = preparation_started.clone();
                Box::pin(async move {
                    preparation_started.store(true, std::sync::atomic::Ordering::SeqCst);
                    release_preparation_receiver
                        .await
                        .expect("the test should release request preparation");
                })
            }
        });

        let (cli_requests, cli_receiver) = mpsc::unbounded();
        cli_requests
            .unbounded_send(cli::CliRequest::Open {
                paths: Vec::new(),
                urls: Vec::new(),
                diff_paths: vec![[
                    path!("/project/old.txt").to_owned(),
                    path!("/project/new.txt").to_owned(),
                ]],
                diff_all: false,
                wsl: None,
                wait: false,
                open_behavior: cli::OpenBehavior::AlwaysNew,
                env: None,
                user_data_dir: None,
                dev_container: false,
                cwd: Some(PathBuf::from(path!("/project"))),
            })
            .expect("the startup CLI request should be queued");
        let responses = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let request = OpenRequest {
            kind: Some(OpenRequestKind::CliConnection((
                cli_receiver,
                Box::new(RecordingResponses(responses.clone())),
            ))),
            ..OpenRequest::default()
        };
        let (deadline_sender, deadline_receiver) = futures::channel::oneshot::channel();
        let startup_task = cx.update(|cx| {
            crate::open_startup_request(
                request,
                app_state.clone(),
                async move {
                    deadline_receiver.await.ok();
                },
                cx,
            )
        });

        let mut steps = 0;
        while !preparation_started.load(std::sync::atomic::Ordering::SeqCst) {
            steps += 1;
            assert!(steps < 100_000, "request preparation did not start");
            if !cx.executor().tick() {
                cx.executor().advance_clock(Duration::from_millis(1));
            }
        }
        deadline_sender
            .send(())
            .expect("the foreground deadline should still be pending");

        steps = 0;
        while !responses
            .lock()
            .iter()
            .any(|response| matches!(response, cli::CliResponse::Exit { .. }))
        {
            steps += 1;
            assert!(steps < 100_000, "the timed-out request did not fail");
            if !cx.executor().tick() {
                cx.executor().advance_clock(Duration::from_millis(1));
            }
        }
        assert!(matches!(
            responses.lock().iter().find_map(|response| match response {
                cli::CliResponse::Exit { status } => Some(*status),
                _ => None,
            }),
            Some(1)
        ));
        assert!(
            cx.windows().is_empty(),
            "no replacement diff window may open"
        );

        release_preparation_sender
            .send(())
            .expect("the test should release request preparation");
        steps = 0;
        while !startup_task.is_ready() {
            steps += 1;
            assert!(steps < 200_000, "the restoration owner did not finish");
            if !cx.executor().tick() {
                cx.executor().advance_clock(Duration::from_millis(1));
            }
        }
        startup_task.await;

        let windows = startup_windows(cx);
        assert_eq!(windows.len(), 2, "the failed candidate must not duplicate");
        for (root, draft) in [
            (path!("/before"), "before draft"),
            (path!("/after"), "after draft"),
        ] {
            let matching_windows = windows
                .iter()
                .filter(|(roots, _)| roots == &[PathBuf::from(root)])
                .collect::<Vec<_>>();
            assert_eq!(matching_windows.len(), 1, "{root} restores exactly once");
            assert!(
                matching_windows[0]
                    .1
                    .iter()
                    .any(|(text, dirty)| text == draft && *dirty)
            );
        }
        assert!(
            windows
                .iter()
                .all(|(_, items)| items.iter().all(|(text, _)| text != "candidate draft"))
        );
        assert!(cx.windows().into_iter().all(|window| {
            window
                .downcast::<MultiWorkspace>()
                .unwrap()
                .read_with(cx, |multi_workspace, cx| {
                    multi_workspace.workspaces().all(|workspace| {
                        workspace
                            .read(cx)
                            .items_of_type::<git_ui_core::file_diff_view::FileDiffView>(cx)
                            .next()
                            .is_none()
                    })
                })
                .unwrap()
        }));
    }

    #[gpui::test]
    async fn test_last_session_diff_target_survives_unrelated_restore_timeout(
        cx: &mut TestAppContext,
    ) {
        struct RecordingResponses(Arc<parking_lot::Mutex<Vec<cli::CliResponse>>>);

        impl cli::CliResponseSink for RecordingResponses {
            fn send(&self, response: cli::CliResponse) -> anyhow::Result<()> {
                self.0.lock().push(response);
                Ok(())
            }
        }

        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "project": { "old.txt": "old", "new.txt": "new" },
                    "unrelated": {
                        "slow": { "child.txt": "slow subtree" },
                    },
                    "unrelated-second": { "note.txt": "second unrelated workspace" },
                    "later": { "note.txt": "later workspace" },
                }),
            )
            .await;
        let unrelated_window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/unrelated"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(unrelated_window, "unrelated draft", cx).await;
        let second_unrelated_window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/unrelated-second"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(second_unrelated_window, "second unrelated draft", cx).await;
        let project_window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(project_window, "candidate draft", cx).await;
        let later_window =
            open_test_workspace_paths(vec![PathBuf::from(path!("/later"))], app_state.clone(), cx)
                .await
                .window;
        add_unsaved_buffer(later_window, "later draft", cx).await;
        let old_window_order = [
            path!("/later"),
            path!("/project"),
            path!("/unrelated-second"),
            path!("/unrelated"),
        ]
        .into_iter()
        .map(|root| {
            cx.windows()
                .into_iter()
                .find(|window| {
                    window
                        .downcast::<MultiWorkspace>()
                        .expect("startup test windows should be workspaces")
                        .read_with(cx, |multi_workspace, cx| {
                            multi_workspace
                                .workspace()
                                .read(cx)
                                .root_paths(cx)
                                .iter()
                                .any(|workspace_root| workspace_root.as_ref() == Path::new(root))
                        })
                        .expect("the saved workspace should remain open")
                })
                .expect("each requested window should be open before restart")
                .window_id()
        })
        .collect();
        restart_startup_test_session_with_window_order(&app_state, Some(old_window_order), cx)
            .await;
        let restore_order = cx
            .update(|cx| {
                let app_state = app_state.clone();
                cx.spawn(async move |cx| {
                    crate::restorable_workspace_locations(cx, &app_state).await
                })
            })
            .await
            .expect("the session workspace query should succeed")
            .expect("the saved session should have restorable workspaces");
        assert_eq!(
            restore_order
                .iter()
                .map(|workspace| workspace.paths.paths().to_vec())
                .collect::<Vec<_>>(),
            vec![
                vec![PathBuf::from(path!("/unrelated"))],
                vec![PathBuf::from(path!("/unrelated-second"))],
                vec![PathBuf::from(path!("/project"))],
                vec![PathBuf::from(path!("/later"))],
            ]
        );

        let candidate_opened = Rc::new(Cell::new(false));
        let candidate_opened_when_deadline_elapsed = Rc::new(Cell::new(false));
        let restored_roots = Rc::new(parking_lot::Mutex::new(Vec::new()));
        let _workspace_observer = cx.update(|cx| {
            let candidate_opened = candidate_opened.clone();
            let restored_roots = restored_roots.clone();
            cx.observe_new::<MultiWorkspace>(move |multi_workspace, _, cx| {
                let roots = multi_workspace
                    .workspace()
                    .read(cx)
                    .root_paths(cx)
                    .iter()
                    .map(|root| root.to_path_buf())
                    .collect::<Vec<_>>();
                if roots.len() == 1 {
                    restored_roots.lock().push(roots[0].clone());
                }
                if roots
                    .iter()
                    .any(|root| root == Path::new(path!("/project")))
                {
                    candidate_opened.set(true);
                }
            })
        });
        let (read_started_sender, read_started_receiver) = futures::channel::oneshot::channel();
        let (release_read_sender, release_read_receiver) = futures::channel::oneshot::channel();
        let read_completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let read_completed_in_hook = read_completed.clone();
        app_state.fs.as_fake().before_read_dir(
            path!("/unrelated/slow"),
            async move {
                read_started_sender
                    .send(())
                    .expect("the timeout waiter should still be alive");
                release_read_receiver
                    .await
                    .expect("the test should release the unrelated scan");
                read_completed_in_hook.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            .boxed(),
        );

        let (cli_requests, cli_receiver) = mpsc::unbounded();
        cli_requests
            .unbounded_send(cli::CliRequest::Open {
                paths: Vec::new(),
                urls: Vec::new(),
                diff_paths: vec![[
                    path!("/project/old.txt").to_owned(),
                    path!("/project/new.txt").to_owned(),
                ]],
                diff_all: false,
                wsl: None,
                wait: false,
                open_behavior: cli::OpenBehavior::AlwaysNew,
                env: None,
                user_data_dir: None,
                dev_container: false,
                cwd: Some(PathBuf::from(path!("/project"))),
            })
            .expect("the startup CLI request should be queued");
        let responses = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let request = OpenRequest {
            kind: Some(OpenRequestKind::CliConnection((
                cli_receiver,
                Box::new(RecordingResponses(responses.clone())),
            ))),
            ..OpenRequest::default()
        };
        let startup_task = cx.update(|cx| {
            let candidate_opened = candidate_opened.clone();
            let candidate_opened_when_deadline_elapsed =
                candidate_opened_when_deadline_elapsed.clone();
            crate::open_startup_request(
                request,
                app_state.clone(),
                async move {
                    read_started_receiver
                        .await
                        .expect("the unrelated workspace should start restoring first");
                    candidate_opened_when_deadline_elapsed.set(candidate_opened.get());
                },
                cx,
            )
        });
        let mut steps = 0;
        while !responses
            .lock()
            .iter()
            .any(|response| matches!(response, cli::CliResponse::Exit { .. }))
        {
            steps += 1;
            assert!(steps < 100_000, "the startup CLI request did not finish");
            if !cx.executor().tick() {
                cx.executor().advance_clock(Duration::from_millis(1));
            }
        }

        assert!(
            !candidate_opened_when_deadline_elapsed.get(),
            "the unrelated workspace must hit the deadline before the exact candidate"
        );
        let exit_status = responses.lock().iter().find_map(|response| match response {
            cli::CliResponse::Exit { status } => Some(*status),
            _ => None,
        });
        assert!(matches!(exit_status, Some(0 | 1)));
        assert_eq!(exit_status, Some(1));
        assert!(
            !startup_windows(cx)
                .iter()
                .any(|(_, items)| items.iter().any(|(text, _)| text == "candidate draft")),
            "the candidate must not start restoring after the foreground deadline"
        );
        assert!(
            cx.windows().into_iter().all(|window| {
                window
                    .downcast::<MultiWorkspace>()
                    .expect("startup test windows should be workspaces")
                    .read_with(cx, |multi_workspace, cx| {
                        multi_workspace.workspaces().all(|workspace| {
                            workspace
                                .read(cx)
                                .items_of_type::<git_ui_core::file_diff_view::FileDiffView>(cx)
                                .next()
                                .is_none()
                        })
                    })
                    .expect("restored test windows should remain open")
            }),
            "the failed request must not create an untargeted diff window"
        );

        release_read_sender
            .send(())
            .expect("the unrelated scan should still be waiting");
        steps = 0;
        while !startup_task.is_ready() {
            steps += 1;
            assert!(
                steps < 200_000,
                "the owned session restoration continuation did not finish"
            );
            if !cx.executor().tick() {
                cx.executor().advance_clock(Duration::from_millis(1));
            }
        }
        startup_task.await;
        assert!(read_completed.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            *restored_roots.lock(),
            [
                path!("/unrelated"),
                path!("/unrelated-second"),
                path!("/project"),
                path!("/later"),
            ]
            .map(PathBuf::from),
            "saved workspaces should resume in their serialized order"
        );

        let windows = startup_windows(cx);
        assert_eq!(windows.len(), 4, "all four saved windows must be restored");
        for (root, draft) in [
            (path!("/unrelated"), "unrelated draft"),
            (path!("/unrelated-second"), "second unrelated draft"),
            (path!("/project"), "candidate draft"),
            (path!("/later"), "later draft"),
        ] {
            let matching_windows = windows
                .iter()
                .filter(|(roots, _)| roots == &[PathBuf::from(root)])
                .collect::<Vec<_>>();
            assert_eq!(
                matching_windows.len(),
                1,
                "{root} must restore exactly once"
            );
            assert!(
                matching_windows[0]
                    .1
                    .iter()
                    .any(|(text, dirty)| text == draft && *dirty)
            );
        }

        let diff_roots = cx
            .windows()
            .into_iter()
            .filter_map(|window| {
                window
                    .downcast::<MultiWorkspace>()
                    .unwrap()
                    .read_with(cx, |multi_workspace, cx| {
                        multi_workspace
                            .workspace()
                            .read(cx)
                            .items_of_type::<git_ui_core::file_diff_view::FileDiffView>(cx)
                            .next()
                            .map(|_| {
                                multi_workspace
                                    .workspace()
                                    .read(cx)
                                    .root_paths(cx)
                                    .iter()
                                    .map(|root| root.to_path_buf())
                                    .collect::<Vec<_>>()
                            })
                    })
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(
            diff_roots.is_empty(),
            "a failed request must not open a diff"
        );
    }

    #[gpui::test]
    async fn test_last_session_diff_only_uses_exact_target_without_global_workspace_lookup(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "project": { "old.txt": "old", "new.txt": "new" },
                }),
            )
            .await;
        open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_connection(cli::CliRequest::Open {
            paths: Vec::new(),
            urls: Vec::new(),
            diff_paths: vec![[
                path!("/project/old.txt").to_owned(),
                path!("/project/new.txt").to_owned(),
            ]],
            diff_all: false,
            wsl: None,
            wait: false,
            open_behavior: cli::OpenBehavior::AlwaysNew,
            env: None,
            user_data_dir: None,
            dev_container: false,
            cwd: Some(PathBuf::from(path!("/project"))),
        });
        let lookup_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (deadline_tx, deadline_rx) = futures::channel::oneshot::channel();
        let deadline_tx = Arc::new(parking_lot::Mutex::new(Some(deadline_tx)));
        let _opens_hook = crate::set_requested_project_opens_hook({
            let lookup_count = lookup_count.clone();
            move || {
                let lookup_count = lookup_count.clone();
                let deadline_tx = deadline_tx.clone();
                Box::pin(async move {
                    if lookup_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                        if let Some(deadline_tx) = deadline_tx.lock().take() {
                            deadline_tx.send(()).ok();
                        }
                        futures::future::pending::<()>().await;
                    }
                })
            }
        });
        cx.update(|cx| {
            crate::open_startup_request(
                request,
                app_state.clone(),
                async move {
                    deadline_rx.await.ok();
                },
                cx,
            )
        })
        .await;
        cx.run_until_parked();

        assert_eq!(lookup_count.load(std::sync::atomic::Ordering::SeqCst), 0);
        let windows = startup_windows(cx);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].0, vec![PathBuf::from(path!("/project"))]);
        let window = cx
            .windows()
            .into_iter()
            .map(|window| window.downcast::<MultiWorkspace>().unwrap())
            .find(|window| {
                window
                    .read_with(cx, |multi_workspace, cx| {
                        multi_workspace
                            .workspace()
                            .read(cx)
                            .active_item_as::<git_ui_core::file_diff_view::FileDiffView>(cx)
                            .is_some()
                    })
                    .is_ok_and(|contains_diff| contains_diff)
            })
            .expect("the diff should open in the restored workspace");
        window
            .read_with(cx, |multi_workspace, cx| {
                assert_eq!(
                    multi_workspace
                        .workspace()
                        .read(cx)
                        .root_paths(cx)
                        .iter()
                        .map(|path| path.to_path_buf())
                        .collect::<Vec<_>>(),
                    vec![PathBuf::from(path!("/project"))]
                );
                assert!(
                    multi_workspace
                        .workspace()
                        .read(cx)
                        .active_item_as::<git_ui_core::file_diff_view::FileDiffView>(cx)
                        .is_some()
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_last_session_always_new_diff_only_uses_project_only_workspace_with_overlapping_roots(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "project": { "old.txt": "old", "new.txt": "new", "note.txt": "project" },
                    "other": { "note.txt": "other" },
                }),
            )
            .await;
        let project_window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(project_window, "project draft", cx).await;
        let multi_root_window = open_test_workspace_paths(
            vec![
                PathBuf::from(path!("/project")),
                PathBuf::from(path!("/other")),
            ],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(multi_root_window, "multi-root draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_connection(cli::CliRequest::Open {
            paths: Vec::new(),
            urls: Vec::new(),
            diff_paths: vec![[
                path!("/project/old.txt").to_owned(),
                path!("/project/new.txt").to_owned(),
            ]],
            diff_all: false,
            wsl: None,
            wait: false,
            open_behavior: cli::OpenBehavior::AlwaysNew,
            env: None,
            user_data_dir: None,
            dev_container: false,
            cwd: Some(PathBuf::from(path!("/project"))),
        });
        open_on_startup(request, &app_state, cx).await;

        let windows = startup_windows(cx);
        assert_eq!(windows.len(), 2);
        assert!(windows.iter().any(|(roots, items)| {
            roots == &[PathBuf::from(path!("/project"))]
                && items
                    .iter()
                    .any(|(text, dirty)| text == "project draft" && *dirty)
        }));
        assert!(windows.iter().any(|(roots, items)| {
            roots.len() == 2
                && roots.contains(&PathBuf::from(path!("/other")))
                && roots.contains(&PathBuf::from(path!("/project")))
                && items
                    .iter()
                    .any(|(text, dirty)| text == "multi-root draft" && *dirty)
        }));
        let diff_window = cx
            .windows()
            .into_iter()
            .map(|window| window.downcast::<MultiWorkspace>().unwrap())
            .find(|window| {
                window
                    .read_with(cx, |multi_workspace, cx| {
                        multi_workspace
                            .workspace()
                            .read(cx)
                            .active_item_as::<git_ui_core::file_diff_view::FileDiffView>(cx)
                            .is_some()
                    })
                    .is_ok_and(|matches| matches)
            })
            .expect("the diff should open in the exact project workspace");
        diff_window
            .read_with(cx, |multi_workspace, cx| {
                assert_eq!(
                    multi_workspace
                        .workspace()
                        .read(cx)
                        .root_paths(cx)
                        .iter()
                        .map(|path| path.to_path_buf())
                        .collect::<Vec<_>>(),
                    vec![PathBuf::from(path!("/project"))]
                );
                let workspace = multi_workspace.workspace().read(cx);
                assert_eq!(
                    workspace
                        .active_item(cx)
                        .map(|item| item.tab_content_text(0, cx).to_string()),
                    Some("old.txt ↔ new.txt".to_owned())
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_last_workspace_always_new_diff_only_opens_single_requested_window(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "project": { "old.txt": "old", "new.txt": "new" } }),
            )
            .await;
        open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await;
        restart_startup_test_session(&app_state, cx).await;

        let restored_windows = Rc::new(Cell::new(0));
        let _window_subscription = cx.update(|cx| {
            let restored_windows = restored_windows.clone();
            cx.observe_new::<MultiWorkspace>(move |_, _, _| {
                restored_windows.set(restored_windows.get() + 1);
            })
        });

        let (request, _cli) = cli_connection(cli::CliRequest::Open {
            paths: Vec::new(),
            urls: Vec::new(),
            diff_paths: vec![[
                path!("/project/old.txt").to_owned(),
                path!("/project/new.txt").to_owned(),
            ]],
            diff_all: false,
            wsl: None,
            wait: false,
            open_behavior: cli::OpenBehavior::AlwaysNew,
            env: None,
            user_data_dir: None,
            dev_container: false,
            cwd: Some(PathBuf::from(path!("/project"))),
        });
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(restored_windows.get(), 1);
        let windows = startup_windows(cx);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].0, vec![PathBuf::from(path!("/project"))]);
        let window = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        window
            .read_with(cx, |multi_workspace, cx| {
                assert!(
                    multi_workspace
                        .workspace()
                        .read(cx)
                        .active_item_as::<git_ui_core::file_diff_view::FileDiffView>(cx)
                        .is_some()
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn test_always_new_diff_only_saved_workspace_routing_eligibility(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);
        let preservation_enabled =
            |open_behavior, env, dev_container, cwd, paths, diff_paths, urls, wait| {
                let request = cli::CliRequest::Open {
                    paths,
                    urls,
                    diff_paths,
                    diff_all: false,
                    wsl: None,
                    wait,
                    open_behavior,
                    env,
                    user_data_dir: None,
                    dev_container,
                    cwd,
                };
                cx.update(|cx| {
                    crate::RequestedPaths::of_cli_request(&request, cx)
                        .is_some_and(|requested| requested.routes_diff_to_restored_workspace)
                })
            };
        let paths = Vec::new();
        let urls = Vec::new();
        let diff_paths = vec![[
            path!("/project/old.txt").to_owned(),
            path!("/project/new.txt").to_owned(),
        ]];
        let cwd = Some(PathBuf::from(path!("/project")));
        let behavior = cli::OpenBehavior::AlwaysNew;

        assert!(preservation_enabled(
            behavior,
            None,
            false,
            cwd.clone(),
            paths.clone(),
            diff_paths.clone(),
            urls.clone(),
            false,
        ));
        assert!(!preservation_enabled(
            behavior,
            Some(terminal_environment()),
            false,
            cwd.clone(),
            paths.clone(),
            diff_paths.clone(),
            urls.clone(),
            false,
        ));
        assert!(!preservation_enabled(
            behavior,
            None,
            true,
            cwd.clone(),
            paths.clone(),
            diff_paths.clone(),
            urls.clone(),
            false,
        ));
        assert!(!preservation_enabled(
            behavior,
            Some(terminal_environment()),
            true,
            cwd.clone(),
            paths.clone(),
            diff_paths.clone(),
            urls.clone(),
            false,
        ));
        assert!(!preservation_enabled(
            behavior,
            None,
            false,
            None,
            paths.clone(),
            diff_paths.clone(),
            urls.clone(),
            false,
        ));
        assert!(!preservation_enabled(
            behavior,
            None,
            false,
            cwd.clone(),
            vec![path!("/project").to_owned()],
            diff_paths.clone(),
            urls.clone(),
            false,
        ));
        assert!(!preservation_enabled(
            behavior,
            None,
            false,
            cwd.clone(),
            paths.clone(),
            Vec::new(),
            urls.clone(),
            false,
        ));
        assert!(!preservation_enabled(
            behavior,
            None,
            false,
            cwd.clone(),
            paths.clone(),
            diff_paths.clone(),
            vec!["zed://project".to_owned()],
            false,
        ));
        assert!(!preservation_enabled(
            behavior,
            None,
            false,
            cwd.clone(),
            paths.clone(),
            diff_paths.clone(),
            urls.clone(),
            true,
        ));
        for open_behavior in [
            cli::OpenBehavior::Default,
            cli::OpenBehavior::PreferNewWindow,
            cli::OpenBehavior::Add,
            cli::OpenBehavior::ExistingWindow,
            cli::OpenBehavior::Classic,
            cli::OpenBehavior::Reuse,
        ] {
            assert!(!preservation_enabled(
                open_behavior,
                None,
                false,
                cwd.clone(),
                paths.clone(),
                diff_paths.clone(),
                urls.clone(),
                false,
            ));
        }
    }

    #[gpui::test]
    async fn test_cold_start_diff_only_request_uses_cwd_as_workspace_root(cx: &mut TestAppContext) {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "project": { "old.txt": "old", "new.txt": "new" } }),
            )
            .await;
        let saved_placements = cx
            .update(|cx| {
                let app_state = app_state.clone();
                cx.spawn(async move |cx| {
                    crate::restorable_workspace_locations(cx, &app_state).await
                })
            })
            .await
            .expect("the session workspace query should succeed");
        assert!(saved_placements.is_none_or(|placements| placements.is_empty()));
        let (request, _cli) = cli_connection(cli::CliRequest::Open {
            paths: Vec::new(),
            urls: Vec::new(),
            diff_paths: vec![[
                path!("/project/old.txt").to_owned(),
                path!("/project/new.txt").to_owned(),
            ]],
            diff_all: false,
            wsl: None,
            wait: false,
            open_behavior: cli::OpenBehavior::AlwaysNew,
            env: None,
            user_data_dir: None,
            dev_container: false,
            cwd: Some(PathBuf::from(path!("/project"))),
        });
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(startup_windows(cx).len(), 1);
        assert_eq!(
            startup_windows(cx)[0].0,
            vec![PathBuf::from(path!("/project"))]
        );
        let window = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        window
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                assert_eq!(
                    workspace
                        .active_item(cx)
                        .map(|item| item.tab_content_text(0, cx).to_string()),
                    Some("old.txt ↔ new.txt".to_owned())
                );
                let diff_view = workspace
                    .active_item_as::<git_ui_core::file_diff_view::FileDiffView>(cx)
                    .expect("the requested diff view should be active");
                let diff_view = diff_view.read(cx);
                assert_eq!(
                    diff_view
                        .active_project_path(cx)
                        .and_then(|path| workspace.project().read(cx).absolute_path(&path, cx)),
                    Some(PathBuf::from(path!("/project/new.txt")))
                );
                let project = workspace.project().read(cx);
                for path in [path!("/project/old.txt"), path!("/project/new.txt")] {
                    let project_path = project
                        .find_project_path(path, cx)
                        .expect("both diff operands should resolve in the cwd workspace");
                    assert!(
                        project.has_open_buffer(project_path, cx),
                        "both diff operands should be open in the cwd workspace"
                    );
                }
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_last_workspace_startup_ignored_file_does_not_restore_parent_workspace(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                    settings.workspace.cli_default_open_behavior =
                        Some(settings::CliDefaultOpenBehavior::NewWindow);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "project": {
                        ".git": {},
                        ".gitignore": "ignored/\n",
                        "ignored": { "file.txt": "requested" },
                        "tracked.txt": "tracked",
                    },
                }),
            )
            .await;
        let window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(window, "saved draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let file_url =
            url::Url::from_file_path(Path::new(path!("/project/ignored/file.txt"))).unwrap();
        let (request, _cli) = cli_connection(cli_open_request(
            &[],
            &[file_url.to_string()],
            cli::OpenBehavior::Default,
            None,
        ));
        open_on_startup(request, &app_state, cx).await;

        let windows = startup_windows(cx);
        assert_eq!(windows.len(), 1);
        assert_ne!(windows[0].0, vec![PathBuf::from(path!("/project"))]);
        assert!(
            !windows[0]
                .1
                .iter()
                .any(|(text, dirty)| text == "saved draft" && *dirty)
        );
        assert_eq!(cx.windows().len(), 1);
        let requested_path = PathBuf::from(path!("/project/ignored/file.txt"));
        let window = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        window
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                let editor = workspace
                    .active_item_as::<Editor>(cx)
                    .expect("the ignored requested file should be active");
                assert_eq!(
                    editor
                        .read(cx)
                        .active_project_path(cx)
                        .and_then(|path| workspace.project().read(cx).absolute_path(&path, cx)),
                    Some(requested_path)
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_last_workspace_startup_tracked_file_reuses_parent_workspace(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                    settings.workspace.cli_default_open_behavior =
                        Some(settings::CliDefaultOpenBehavior::NewWindow);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "project": {
                        ".git": {},
                        ".gitignore": "ignored/\n",
                        "ignored": { "file.txt": "ignored" },
                        "tracked.txt": "tracked",
                    },
                }),
            )
            .await;
        let window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(window, "saved draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let file_url = url::Url::from_file_path(Path::new(path!("/project/tracked.txt"))).unwrap();
        let (request, _cli) = cli_connection(cli_open_request(
            &[],
            &[file_url.to_string()],
            cli::OpenBehavior::Default,
            None,
        ));
        open_on_startup(request, &app_state, cx).await;

        let windows = startup_windows(cx);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].0, vec![PathBuf::from(path!("/project"))]);
        assert_eq!(
            windows[0]
                .1
                .iter()
                .filter(|(text, dirty)| text == "saved draft" && *dirty)
                .count(),
            1
        );
        let requested_path = PathBuf::from(path!("/project/tracked.txt"));
        let window = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        window
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                let editor = workspace
                    .active_item_as::<Editor>(cx)
                    .expect("the tracked requested file should be active");
                assert_eq!(
                    editor
                        .read(cx)
                        .active_project_path(cx)
                        .and_then(|path| workspace.project().read(cx).absolute_path(&path, cx)),
                    Some(requested_path)
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_last_workspace_no_argument_startup_restores_saved_workspace(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/"), json!({ "folder": { "note.txt": "saved" } }))
            .await;
        open_test_workspace_paths(vec![PathBuf::from(path!("/folder"))], app_state.clone(), cx)
            .await;
        restart_startup_test_session(&app_state, cx).await;

        let mut async_cx = cx.to_async();
        crate::restore_or_create_workspace(app_state, &mut async_cx)
            .await
            .unwrap();

        assert_eq!(startup_windows(cx).len(), 1);
        assert_eq!(
            startup_windows(cx)[0].0,
            vec![PathBuf::from(path!("/folder"))]
        );
    }

    #[gpui::test]
    async fn test_non_last_workspace_startup_restoration_behavior_is_unchanged(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::EmptyTab);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "folder": { "note.txt": "saved" }, "outside.txt": "outside" }),
            )
            .await;
        open_test_workspace_paths(vec![PathBuf::from(path!("/folder"))], app_state.clone(), cx)
            .await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) =
            cli_request(&[path!("/outside.txt")], cli::OpenBehavior::ExistingWindow);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/outside.txt"))],
                vec![("outside".to_owned(), false)],
            )]
        );
    }

    #[gpui::test]
    async fn test_last_workspace_startup_terminal_file_request_opens_only_requested_window(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "folder": { "requested.txt": "requested" } }),
            )
            .await;
        let window =
            open_test_workspace_paths(vec![PathBuf::from(path!("/folder"))], app_state.clone(), cx)
                .await
                .window;
        add_unsaved_buffer(window, "draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = terminal_cli_request(
            &[path!("/folder/requested.txt")],
            cli::OpenBehavior::Default,
        );
        let created_windows = Rc::new(Cell::new(0));
        let _window_subscription = cx.update(|cx| {
            let created_windows = created_windows.clone();
            cx.observe_new::<MultiWorkspace>(move |_, _, _| {
                created_windows.set(created_windows.get() + 1);
            })
        });
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(created_windows.get(), 1);
        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/folder/requested.txt"))],
                vec![("requested".to_owned(), false)],
            )]
        );
        assert_eq!(
            cli_environment_of(path!("/folder/requested.txt"), cx),
            Some("cli".to_owned())
        );
    }

    #[gpui::test]
    async fn test_startup_file_request_without_a_saved_session_opens_only_the_file(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/"), json!({ "outside.txt": "outside" }))
            .await;
        let (request, _cli) =
            terminal_cli_request(&[path!("/outside.txt")], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/outside.txt"))],
                vec![("outside".to_owned(), false)]
            )]
        );
        assert_eq!(
            cli_environment_of(path!("/outside.txt"), cx),
            Some("cli".to_owned())
        );
    }

    #[gpui::test]
    async fn test_startup_folder_request_for_a_restored_folder_opens_it_once_with_its_environment(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let (request, _cli) =
            terminal_cli_request(&[path!("/project")], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                other_window(),
                project_window_with(&[("project draft", true)]),
            ]
        );
        assert_eq!(
            cli_environment_of(path!("/project"), cx),
            Some("cli".to_owned())
        );
        assert_eq!(cli_environment_of(path!("/other"), cx), None);
        assert_eq!(
            active_window_roots(cx),
            vec![PathBuf::from(path!("/project"))]
        );
    }

    #[gpui::test]
    async fn test_startup_new_window_request_for_a_restored_folder_and_a_file_in_it_opens_it_once(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let (request, _cli) = cli_request(
            &[path!("/project"), path!("/project/file.txt")],
            cli::OpenBehavior::AlwaysNew,
        );
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx)
                .into_iter()
                .map(|(roots, _)| roots)
                .collect::<Vec<_>>(),
            vec![
                vec![PathBuf::from(path!("/other"))],
                vec![PathBuf::from(path!("/project"))],
            ]
        );
    }

    #[gpui::test]
    async fn test_startup_folder_request_for_a_new_folder_opens_its_own_window(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let (request, _cli) =
            terminal_cli_request(&[path!("/new")], cli::OpenBehavior::ExistingWindow);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                (vec![PathBuf::from(path!("/new"))], Vec::new()),
                other_window(),
                project_window_with(&[("project draft", true)]),
            ]
        );
        assert_eq!(
            cli_environment_of(path!("/new"), cx),
            Some("cli".to_owned())
        );
        assert_eq!(active_window_roots(cx), vec![PathBuf::from(path!("/new"))]);
    }

    #[gpui::test]
    async fn test_startup_folder_request_without_the_cli_opens_its_own_window(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let request = OpenRequest {
            open_paths: vec![path!("/new").to_owned()],
            ..OpenRequest::default()
        };
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                (vec![PathBuf::from(path!("/new"))], Vec::new()),
                other_window(),
                project_window_with(&[("project draft", true)]),
            ]
        );
        assert_eq!(active_window_roots(cx), vec![PathBuf::from(path!("/new"))]);
    }

    #[gpui::test]
    async fn test_startup_new_window_request_restores_a_window_without_folders(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_session_without_folders(cx).await;
        let (request, _cli) = cli_request(&[], cli::OpenBehavior::AlwaysNew);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                (Vec::new(), vec![(String::new(), false)]),
                (Vec::new(), vec![("UNSAVED".to_owned(), true)]),
            ]
        );
    }

    #[gpui::test]
    async fn test_bare_startup_cli_request_restores_the_session_once(cx: &mut TestAppContext) {
        let app_state = save_project_and_other_session(cx).await;
        let (request, _cli) = cli_request(&[], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                other_window(),
                project_window_with(&[("project draft", true)]),
            ]
        );
    }

    #[gpui::test]
    async fn test_startup_link_request_opens_only_its_window(cx: &mut TestAppContext) {
        let app_state = save_project_and_other_session(cx).await;
        let request = OpenRequest {
            kind: Some(OpenRequestKind::GitCommit {
                sha: "0123456789abcdef".to_owned(),
            }),
            open_paths: vec![path!("/new").to_owned()],
            ..OpenRequest::default()
        };
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(vec![PathBuf::from(path!("/new"))], Vec::new())]
        );
    }

    async fn save_session_with_a_project_tab(cx: &mut TestAppContext) -> Arc<AppState> {
        let app_state = init_startup_test(cx).await;
        let fs = app_state.fs.as_fake();
        fs.insert_tree(
            path!("/"),
            json!({
                "project": { "file.txt": "project file" },
                "new": { "readme.txt": "readme" },
                "outside.txt": "outside",
            }),
        )
        .await;
        open_test_workspace_paths(
            vec![
                PathBuf::from(path!("/project")),
                PathBuf::from(path!("/project/file.txt")),
            ],
            app_state.clone(),
            cx,
        )
        .await;
        restart_startup_test_session(&app_state, cx).await;
        app_state
    }

    fn run_until_a_window_opens(cx: &mut TestAppContext) {
        let mut steps = 0;
        while cx.windows().is_empty() {
            steps += 1;
            assert!(steps < 100_000, "no window was opened");
            if !cx.executor().tick() {
                cx.executor().advance_clock(Duration::from_millis(1));
            }
        }
    }

    #[gpui::test]
    async fn test_last_session_diff_only_fails_when_saved_workspace_read_fails(
        cx: &mut TestAppContext,
    ) {
        struct RecordingResponses(Arc<parking_lot::Mutex<Vec<cli::CliResponse>>>);

        impl cli::CliResponseSink for RecordingResponses {
            fn send(&self, response: cli::CliResponse) -> anyhow::Result<()> {
                self.0.lock().push(response);
                Ok(())
            }
        }

        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({"project": {"old.txt": "old", "new.txt": "new"}}),
            )
            .await;
        let _fail_read = crate::fail_restorable_workspaces_for_test();
        let (cli_requests, cli_receiver) = mpsc::unbounded();
        cli_requests
            .unbounded_send(cli::CliRequest::Open {
                paths: Vec::new(),
                urls: Vec::new(),
                diff_paths: vec![[
                    path!("/project/old.txt").to_owned(),
                    path!("/project/new.txt").to_owned(),
                ]],
                diff_all: false,
                wsl: None,
                wait: false,
                open_behavior: cli::OpenBehavior::AlwaysNew,
                env: None,
                user_data_dir: None,
                dev_container: false,
                cwd: Some(PathBuf::from(path!("/project"))),
            })
            .expect("the startup CLI request should be queued");
        let responses = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let request = OpenRequest {
            kind: Some(OpenRequestKind::CliConnection((
                cli_receiver,
                Box::new(RecordingResponses(responses.clone())),
            ))),
            ..OpenRequest::default()
        };

        let startup_task = cx.update(|cx| {
            crate::open_startup_request(request, app_state, futures::future::pending(), cx)
        });
        startup_task.await;

        assert!(matches!(
            responses.lock().iter().find_map(|response| match response {
                cli::CliResponse::Exit { status } => Some(*status),
                _ => None,
            }),
            Some(1)
        ));
        assert!(
            cx.windows().is_empty(),
            "an unreadable saved-workspace list must not create a replacement workspace"
        );
    }

    #[gpui::test]
    async fn test_last_session_diff_only_fails_when_saved_root_metadata_fails(
        cx: &mut TestAppContext,
    ) {
        struct RecordingResponses(Arc<parking_lot::Mutex<Vec<cli::CliResponse>>>);

        impl cli::CliResponseSink for RecordingResponses {
            fn send(&self, response: cli::CliResponse) -> anyhow::Result<()> {
                self.0.lock().push(response);
                Ok(())
            }
        }

        let app_state = init_startup_test(cx).await;
        let fs = app_state.fs.as_fake();
        fs.insert_tree(
            path!("/"),
            json!({ "project": { "old.txt": "old", "new.txt": "new" } }),
        )
        .await;
        let window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        add_unsaved_buffer(window, "saved draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;

        fs.set_metadata_error(
            path!("/project"),
            Some("temporary metadata failure".to_owned()),
        );
        let (cli_requests, cli_receiver) = mpsc::unbounded();
        cli_requests
            .unbounded_send(cli::CliRequest::Open {
                paths: Vec::new(),
                urls: Vec::new(),
                diff_paths: vec![[
                    path!("/project/old.txt").to_owned(),
                    path!("/project/new.txt").to_owned(),
                ]],
                diff_all: false,
                wsl: None,
                wait: false,
                open_behavior: cli::OpenBehavior::AlwaysNew,
                env: None,
                user_data_dir: None,
                dev_container: false,
                cwd: Some(PathBuf::from(path!("/project"))),
            })
            .expect("the startup CLI request should be queued");
        let responses = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let request = OpenRequest {
            kind: Some(OpenRequestKind::CliConnection((
                cli_receiver,
                Box::new(RecordingResponses(responses.clone())),
            ))),
            ..OpenRequest::default()
        };

        let startup_task = cx.update(|cx| {
            crate::open_startup_request(request, app_state.clone(), futures::future::pending(), cx)
        });
        startup_task.await;

        assert!(matches!(
            responses.lock().iter().find_map(|response| match response {
                cli::CliResponse::Exit { status } => Some(*status),
                _ => None,
            }),
            Some(1)
        ));
        assert!(
            cx.windows().is_empty(),
            "an indeterminate saved root must not create a replacement or diff window"
        );

        fs.set_metadata_error(path!("/project"), None);
        let mut async_cx = cx.to_async();
        crate::restore_or_create_workspace(app_state.clone(), &mut async_cx)
            .await
            .expect("saved workspace data should remain restorable");
        assert_eq!(
            startup_windows(cx),
            vec![project_window_with(&[("saved draft", true)])],
            "the saved workspace and dirty draft must remain recoverable after the failed request"
        );
    }

    #[gpui::test]
    async fn test_startup_file_request_opens_after_the_session_is_restored(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_session_with_a_project_tab(cx).await;
        let (request, _cli) = cli_request(&[path!("/outside.txt")], cli::OpenBehavior::Default);
        let mut ready = cx.update(|cx| {
            crate::open_startup_request(request, app_state.clone(), futures::future::pending(), cx)
        });
        run_until_a_window_opens(cx);
        assert!((&mut ready).now_or_never().is_none());
        assert_eq!(
            startup_windows(cx)
                .into_iter()
                .map(|(roots, _)| roots)
                .collect::<Vec<_>>(),
            vec![vec![PathBuf::from(path!("/project"))]]
        );

        ready.await;
        cx.run_until_parked();
        assert_eq!(
            startup_windows(cx),
            vec![project_window_with(&[
                ("outside", false),
                ("project file", false)
            ])]
        );
    }

    #[gpui::test]
    async fn test_startup_folder_request_does_not_join_an_open_window(cx: &mut TestAppContext) {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "open": { "a.txt": "" }, "new": { "readme.txt": "readme" } }),
            )
            .await;
        open_test_workspace_paths(vec![PathBuf::from(path!("/open"))], app_state.clone(), cx).await;
        let (request, _cli) = cli_request(&[path!("/new")], cli::OpenBehavior::ExistingWindow);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                (vec![PathBuf::from(path!("/new"))], Vec::new()),
                (vec![PathBuf::from(path!("/open"))], Vec::new()),
            ]
        );
    }

    #[gpui::test]
    async fn test_startup_new_window_file_request_opens_beside_the_restored_session(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let (request, _cli) =
            cli_request(&[path!("/project/file.txt")], cli::OpenBehavior::AlwaysNew);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                other_window(),
                project_window_with(&[("project draft", true)]),
                (
                    vec![PathBuf::from(path!("/project/file.txt"))],
                    vec![("project file".to_owned(), false)]
                ),
            ]
        );
        assert_eq!(
            active_window_roots(cx),
            vec![PathBuf::from(path!("/project/file.txt"))]
        );
    }

    #[gpui::test]
    async fn test_startup_reuse_window_file_request_does_not_replace_a_restored_window(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let (request, _cli) = cli_request(&[path!("/project/file.txt")], cli::OpenBehavior::Reuse);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                other_window(),
                project_window_with(&[("project draft", true)]),
                (
                    vec![PathBuf::from(path!("/project/file.txt"))],
                    vec![("project file".to_owned(), false)]
                ),
            ]
        );
    }

    #[gpui::test]
    async fn test_startup_file_request_reopens_its_own_saved_window_with_its_unsaved_edits(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "project": { "file.txt": "project file" },
                    "notes.txt": "notes",
                }),
            )
            .await;
        open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await;
        let notes_window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/notes.txt"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        notes_window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace
                    .active_item_as::<Editor>(cx)
                    .unwrap()
                    .update(cx, |editor, cx| editor.insert("unsaved ", window, cx));
            })
            .unwrap();
        cx.run_until_parked();
        let edited_notes = startup_windows(cx)
            .into_iter()
            .find(|(roots, _)| roots == &[PathBuf::from(path!("/notes.txt"))])
            .unwrap();
        assert!(edited_notes.1[0].1);
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_request(&[path!("/notes.txt")], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![edited_notes, project_window_with(&[])]
        );
    }

    #[gpui::test]
    async fn test_last_workspace_file_request_reopens_its_own_saved_window_with_unsaved_edits(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "project": { "file.txt": "project file", "notes.txt": "notes" } }),
            )
            .await;
        let notes_window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/project/notes.txt"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        notes_window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace
                    .active_item_as::<Editor>(cx)
                    .unwrap()
                    .update(cx, |editor, cx| editor.insert("unsaved ", window, cx));
            })
            .unwrap();
        cx.run_until_parked();
        let edited_notes = startup_windows(cx)
            .into_iter()
            .find(|(roots, _)| roots == &[PathBuf::from(path!("/project/notes.txt"))])
            .unwrap();
        assert!(
            edited_notes
                .1
                .iter()
                .any(|(text, dirty)| { text.contains("unsaved ") && *dirty })
        );
        open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) =
            cli_request(&[path!("/project/notes.txt")], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(startup_windows(cx), vec![edited_notes]);
        assert_eq!(
            active_window_roots(cx),
            vec![PathBuf::from(path!("/project/notes.txt"))]
        );
    }

    #[gpui::test]
    async fn test_last_workspace_restore_wait_expiration_does_not_leave_duplicate_windows(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.restore_on_startup =
                        Some(settings::RestoreOnStartupBehavior::LastWorkspace);
                });
            });
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "saved": { "note.txt": "saved" }, "outside.txt": "outside" }),
            )
            .await;
        open_test_workspace_paths(vec![PathBuf::from(path!("/saved"))], app_state.clone(), cx)
            .await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) =
            cli_request(&[path!("/outside.txt")], cli::OpenBehavior::ExistingWindow);
        let (restore_timeout, restore_timeout_receiver) = futures::channel::oneshot::channel();
        let restore_timeout = Rc::new(RefCell::new(Some(restore_timeout)));
        let saved_window_observed = Rc::new(Cell::new(false));
        let _project_subscription = cx.update(|cx| {
            let restore_timeout = restore_timeout.clone();
            let saved_window_observed = saved_window_observed.clone();
            cx.observe_new::<MultiWorkspace>(move |multi_workspace, _, cx| {
                let is_saved_window = multi_workspace
                    .workspace()
                    .read(cx)
                    .root_paths(cx)
                    .iter()
                    .any(|root| root.as_ref() == Path::new(path!("/saved")));
                if is_saved_window {
                    saved_window_observed.set(true);
                    if let Some(restore_timeout) = restore_timeout.borrow_mut().take() {
                        restore_timeout.send(()).ok();
                    }
                }
            })
        });
        cx.update(|cx| {
            crate::open_startup_request(
                request,
                app_state.clone(),
                async move {
                    let _ = restore_timeout_receiver.await;
                },
                cx,
            )
        })
        .await;
        cx.run_until_parked();

        assert!(saved_window_observed.get());
        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/outside.txt"))],
                vec![("outside".to_owned(), false)],
            )]
        );
    }

    #[test]
    fn test_remote_active_workspace_with_local_sidebar_is_not_restored_as_local() {
        use workspace::{
            MultiWorkspaceState, ProjectGroupKey, SerializedMultiWorkspace, SerializedProjectGroup,
            SerializedWorkspaceLocation, SessionWorkspace, WorkspaceId,
        };

        let remote_location = SerializedWorkspaceLocation::Remote(
            remote::RemoteConnectionOptions::Ssh(Default::default()),
        );
        let local_sidebar_group = SerializedProjectGroup::from_group(
            &ProjectGroupKey::new(None, workspace::PathList::new(&[path!("/local-sidebar")])),
            true,
        );
        let saved_window = SerializedMultiWorkspace {
            active_workspace: SessionWorkspace {
                workspace_id: WorkspaceId::from_i64(1),
                location: remote_location,
                paths: workspace::PathList::new(&[path!("/remote-project")]),
                window_id: None,
            },
            state: MultiWorkspaceState {
                project_groups: vec![local_sidebar_group],
                ..Default::default()
            },
        };

        assert!(!crate::has_local_active_workspace(&saved_window));
    }

    #[gpui::test]
    async fn test_startup_folder_request_takes_its_project_out_of_a_restored_sidebar(
        cx: &mut TestAppContext,
    ) {
        use util::path_list::PathList;
        use workspace::{OpenMode, ProjectGroupKey};

        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "project": { "file.txt": "" }, "other": { "note.txt": "" } }),
            )
            .await;
        let window = open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.open_project(
                    vec![path!("/other").into()],
                    OpenMode::Add,
                    window,
                    cx,
                )
            })
            .unwrap()
            .await
            .unwrap();
        window
            .update(cx, |multi_workspace, window, cx| {
                let project_workspace = multi_workspace
                    .workspaces()
                    .find(|workspace| {
                        workspace.read(cx).root_paths(cx)
                            == [Arc::from(Path::new(path!("/project")))]
                    })
                    .unwrap()
                    .clone();
                multi_workspace.activate(project_workspace, None, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let project_key = ProjectGroupKey::new(None, PathList::new(&[path!("/project")]));
        let other_key = ProjectGroupKey::new(None, PathList::new(&[path!("/other")]));
        let sidebar_projects = |cx: &TestAppContext| {
            cx.windows()
                .into_iter()
                .filter_map(|window| window.downcast::<MultiWorkspace>())
                .map(|window| {
                    window
                        .read_with(cx, |multi_workspace, _| {
                            multi_workspace.project_group_keys()
                        })
                        .unwrap()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(sidebar_projects(cx).len(), 1);
        assert!(sidebar_projects(cx)[0].contains(&project_key));
        assert!(sidebar_projects(cx)[0].contains(&other_key));
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = terminal_cli_request(&[path!("/other")], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                (vec![PathBuf::from(path!("/other"))], Vec::new()),
                (vec![PathBuf::from(path!("/project"))], Vec::new()),
            ]
        );
        let restored_sidebar = sidebar_projects(cx)
            .into_iter()
            .find(|projects| projects.contains(&project_key))
            .unwrap();
        assert_eq!(restored_sidebar, vec![project_key]);
    }

    #[gpui::test]
    async fn test_startup_folder_request_opens_once_a_folder_that_a_saved_window_now_links_to(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        let fs = app_state.fs.as_fake();
        fs.insert_tree(
            path!("/"),
            json!({ "target": { "file.txt": "" }, "old": { "note.txt": "" } }),
        )
        .await;
        open_test_workspace_paths(vec![PathBuf::from(path!("/target"))], app_state.clone(), cx)
            .await;
        restart_startup_test_session(&app_state, cx).await;
        open_test_workspace_paths(vec![PathBuf::from(path!("/old"))], app_state.clone(), cx).await;
        restart_startup_test_session(&app_state, cx).await;
        fs.remove_dir(
            Path::new(path!("/old")),
            fs::RemoveOptions {
                recursive: true,
                ignore_if_not_exists: false,
            },
        )
        .await
        .unwrap();
        fs.create_symlink(Path::new(path!("/old")), PathBuf::from(path!("/target")))
            .await
            .unwrap();

        let (request, _cli) = cli_request(&[path!("/target")], cli::OpenBehavior::AlwaysNew);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(vec![PathBuf::from(path!("/target"))], Vec::new())]
        );
    }

    #[gpui::test]
    async fn test_startup_folder_request_opens_once_a_folder_that_a_saved_window_now_lies_inside(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        let fs = app_state.fs.as_fake();
        fs.insert_tree(
            path!("/"),
            json!({
                "target": { "file.txt": "", "sub": { "inner.txt": "" } },
                "old": { "note.txt": "" },
            }),
        )
        .await;
        let target_window =
            open_test_workspace_paths(vec![PathBuf::from(path!("/target"))], app_state.clone(), cx)
                .await
                .window;
        add_unsaved_buffer(target_window, "target draft", cx).await;
        restart_startup_test_session(&app_state, cx).await;
        open_test_workspace_paths(
            vec![
                PathBuf::from(path!("/old")),
                PathBuf::from(path!("/target/sub")),
            ],
            app_state.clone(),
            cx,
        )
        .await;
        restart_startup_test_session(&app_state, cx).await;
        fs.remove_dir(
            Path::new(path!("/old")),
            fs::RemoveOptions {
                recursive: true,
                ignore_if_not_exists: false,
            },
        )
        .await
        .unwrap();
        fs.create_symlink(Path::new(path!("/old")), PathBuf::from(path!("/target")))
            .await
            .unwrap();

        let (request, _cli) = cli_request(&[path!("/target")], cli::OpenBehavior::AlwaysNew);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/target"))],
                vec![("target draft".to_owned(), true)]
            )]
        );
    }

    #[gpui::test]
    async fn test_startup_request_opens_without_the_session_when_the_wait_is_over(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let (request, _cli) =
            cli_request(&[path!("/project/file.txt")], cli::OpenBehavior::Default);
        cx.update(|cx| {
            crate::open_startup_request(request, app_state.clone(), futures::future::ready(()), cx)
        })
        .await;
        cx.run_until_parked();

        assert_eq!(startup_windows(cx), vec![project_file_window()]);
    }

    #[gpui::test]
    async fn test_startup_stops_restoring_a_window_that_has_not_opened_when_the_wait_ends(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_session_with_a_project_tab(cx).await;
        let outside_window = (
            vec![PathBuf::from(path!("/outside.txt"))],
            vec![("outside".to_owned(), false)],
        );
        let (end_the_wait, mut wait_ended) = mpsc::unbounded::<()>();
        let _restore_started = cx.update(|cx| {
            cx.observe_new::<Project>(move |_, _, _| {
                end_the_wait.unbounded_send(()).ok();
            })
        });
        let (request, _cli) = cli_request(&[path!("/outside.txt")], cli::OpenBehavior::Default);
        cx.update(|cx| {
            crate::open_startup_request(
                request,
                app_state.clone(),
                async move {
                    wait_ended.next().await;
                },
                cx,
            )
        })
        .await;
        cx.run_until_parked();
        assert_eq!(startup_windows(cx), vec![outside_window.clone()]);

        let (request, _cli) = cli_request(&[], cli::OpenBehavior::ExistingWindow);
        cx.update(|cx| crate::handle_open_request(request, app_state.clone(), cx));
        cx.run_until_parked();
        assert_eq!(
            startup_windows(cx),
            vec![
                outside_window,
                project_window_with(&[("project file", false)])
            ]
        );
    }

    #[gpui::test]
    async fn test_startup_finishes_only_the_window_it_is_restoring_when_the_wait_ends(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "other": { "note.txt": "note" },
                    "project": { "file.txt": "project file" },
                    "outside.txt": "outside",
                }),
            )
            .await;
        for (root, file) in [
            (path!("/other"), path!("/other/note.txt")),
            (path!("/project"), path!("/project/file.txt")),
        ] {
            open_test_workspace_paths(
                vec![PathBuf::from(root), PathBuf::from(file)],
                app_state.clone(),
                cx,
            )
            .await;
        }
        restart_startup_test_session(&app_state, cx).await;

        let (end_the_wait, mut wait_ended) = mpsc::unbounded::<()>();
        let _window_opened = cx.update(|cx| {
            cx.observe_new::<MultiWorkspace>(move |_, _, _| {
                end_the_wait.unbounded_send(()).ok();
            })
        });
        let (request, _cli) = cli_request(&[path!("/outside.txt")], cli::OpenBehavior::Default);
        cx.update(|cx| {
            crate::open_startup_request(
                request,
                app_state.clone(),
                async move {
                    wait_ended.next().await;
                },
                cx,
            )
        })
        .await;
        let windows = cx.windows();
        assert_eq!(windows.len(), 1);
        assert_eq!(cx.read(|cx| cx.active_window()), Some(windows[0]));
        let restored_roots = window_contents(windows[0], cx).0;
        let restored_tab = if restored_roots == [PathBuf::from(path!("/other"))] {
            "note"
        } else {
            "project file"
        };

        cx.run_until_parked();
        let mut expected_windows = vec![
            (restored_roots, vec![(restored_tab.to_owned(), false)]),
            (
                vec![PathBuf::from(path!("/outside.txt"))],
                vec![("outside".to_owned(), false)],
            ),
        ];
        expected_windows.sort();
        assert_eq!(startup_windows(cx), expected_windows);
        assert_eq!(
            active_window_roots(cx),
            vec![PathBuf::from(path!("/outside.txt"))]
        );
    }

    #[gpui::test]
    async fn test_startup_wait_request_opens_without_the_session(cx: &mut TestAppContext) {
        let app_state = save_project_and_other_session(cx).await;
        let mut request = cli_open_request(
            &[path!("/outside.txt")],
            &[],
            cli::OpenBehavior::Default,
            None,
        );
        if let cli::CliRequest::Open { wait, .. } = &mut request {
            *wait = true;
        }
        let (request, _cli) = cli_connection(request);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/outside.txt"))],
                vec![("outside".to_owned(), false)]
            )]
        );
    }

    #[gpui::test]
    async fn test_startup_request_for_a_linked_worktree_leaves_its_repository_to_the_request(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        let fs = app_state.fs.as_fake();
        fs.insert_tree(
            path!("/"),
            json!({
                "repo": { ".git": {}, "file.txt": "" },
                "other": { "note.txt": "" },
            }),
        )
        .await;
        fs.add_linked_worktree_for_repo(
            Path::new(path!("/repo/.git")),
            false,
            git::repository::Worktree {
                path: PathBuf::from(path!("/repo-wt")),
                ref_name: Some("refs/heads/wt".into()),
                sha: "aaa".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
        for root in [path!("/other"), path!("/repo")] {
            open_test_workspace_paths(vec![PathBuf::from(root)], app_state.clone(), cx).await;
        }
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) =
            terminal_cli_request(&[path!("/repo-wt")], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                (vec![PathBuf::from(path!("/other"))], Vec::new()),
                (vec![PathBuf::from(path!("/repo-wt"))], Vec::new()),
            ]
        );
    }

    #[gpui::test]
    async fn test_startup_request_is_handled_as_before_when_the_wait_ends_before_it_is_prepared(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "open": { "a.txt": "" }, "outside.txt": "outside" }),
            )
            .await;
        open_test_workspace_paths(vec![PathBuf::from(path!("/open"))], app_state.clone(), cx).await;
        let (request, _cli) = cli_request(&[path!("/outside.txt")], cli::OpenBehavior::Default);
        cx.update(|cx| {
            crate::open_startup_request(request, app_state.clone(), futures::future::ready(()), cx)
        })
        .await;
        cx.run_until_parked();

        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/open"))],
                vec![("outside".to_owned(), false)]
            )]
        );
    }

    #[gpui::test]
    async fn test_startup_finishes_a_window_restored_through_a_link_when_the_wait_ends(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        let fs = app_state.fs.as_fake();
        fs.insert_tree(
            path!("/"),
            json!({
                "target": { "file.txt": "target file" },
                "old": { "note.txt": "" },
                "outside.txt": "outside",
            }),
        )
        .await;
        open_test_workspace_paths(
            vec![
                PathBuf::from(path!("/target")),
                PathBuf::from(path!("/target/file.txt")),
            ],
            app_state.clone(),
            cx,
        )
        .await;
        restart_startup_test_session(&app_state, cx).await;
        open_test_workspace_paths(vec![PathBuf::from(path!("/old"))], app_state.clone(), cx).await;
        restart_startup_test_session(&app_state, cx).await;
        fs.remove_dir(
            Path::new(path!("/old")),
            fs::RemoveOptions {
                recursive: true,
                ignore_if_not_exists: false,
            },
        )
        .await
        .unwrap();
        fs.create_symlink(Path::new(path!("/old")), PathBuf::from(path!("/target")))
            .await
            .unwrap();

        let (end_the_wait, mut wait_ended) = mpsc::unbounded::<()>();
        let _window_opened = cx.update(|cx| {
            cx.observe_new::<MultiWorkspace>(move |_, _, _| {
                end_the_wait.unbounded_send(()).ok();
            })
        });
        let (request, _cli) = cli_request(&[path!("/outside.txt")], cli::OpenBehavior::Default);
        cx.update(|cx| {
            crate::open_startup_request(
                request,
                app_state.clone(),
                async move {
                    wait_ended.next().await;
                },
                cx,
            )
        })
        .await;
        cx.run_until_parked();

        assert_eq!(
            startup_windows(cx),
            vec![
                (
                    vec![PathBuf::from(path!("/outside.txt"))],
                    vec![("outside".to_owned(), false)]
                ),
                (
                    vec![PathBuf::from(path!("/target"))],
                    vec![("target file".to_owned(), false)]
                ),
            ]
        );
    }

    async fn start_with_a_project_window_that_is_still_restoring(
        cx: &mut TestAppContext,
    ) -> (Arc<AppState>, WindowHandle<MultiWorkspace>) {
        let app_state = save_session_with_a_project_tab(cx).await;
        let project_window = start_until_the_project_window_is_restoring(&app_state, cx).await;
        (app_state, project_window)
    }

    async fn start_until_the_project_window_is_restoring(
        app_state: &Arc<AppState>,
        cx: &mut TestAppContext,
    ) -> WindowHandle<MultiWorkspace> {
        let project_window = start_until_a_window_is_restoring(app_state, cx).await;
        assert_eq!(
            window_contents(project_window.into(), cx),
            (vec![PathBuf::from(path!("/project"))], Vec::new())
        );
        project_window
    }

    async fn start_until_a_window_is_restoring(
        app_state: &Arc<AppState>,
        cx: &mut TestAppContext,
    ) -> WindowHandle<MultiWorkspace> {
        let (end_the_wait, mut wait_ended) = mpsc::unbounded::<()>();
        let _window_opened = cx.update(|cx| {
            cx.observe_new::<MultiWorkspace>(move |_, _, _| {
                end_the_wait.unbounded_send(()).ok();
            })
        });
        let (request, _cli) = cli_request(&[path!("/outside.txt")], cli::OpenBehavior::Default);
        cx.update(|cx| {
            crate::open_startup_request(
                request,
                app_state.clone(),
                async move {
                    wait_ended.next().await;
                },
                cx,
            )
        })
        .await;
        let windows = cx.windows();
        assert_eq!(windows.len(), 1);
        let window = windows[0].downcast::<MultiWorkspace>().unwrap();
        assert!(
            window
                .read_with(cx, |multi_workspace, cx| {
                    multi_workspace.workspace().read(cx).is_restoring()
                })
                .unwrap(),
            "the startup wait must end before the saved tabs are restored"
        );
        window
    }

    fn open_tab_with_text(
        window: WindowHandle<MultiWorkspace>,
        text: &str,
        cx: &mut TestAppContext,
    ) {
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let project = workspace.project().clone();
                    let buffer = project.update(cx, |project, cx| {
                        project.create_local_buffer(text, None, false, cx)
                    });
                    let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project), window, cx));
                    workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
                })
            })
            .unwrap();
    }

    fn project_windows(cx: &TestAppContext) -> Vec<Vec<(String, bool)>> {
        startup_windows(cx)
            .into_iter()
            .filter(|(roots, _)| roots == &[PathBuf::from(path!("/project"))])
            .map(|(_, items)| items)
            .collect()
    }

    #[gpui::test]
    async fn test_quitting_while_a_window_is_still_restoring_keeps_it_in_the_session_with_its_tabs(
        cx: &mut TestAppContext,
    ) {
        let (app_state, _) = start_with_a_project_window_that_is_still_restoring(cx).await;
        quit_without_finishing_restores(cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_request(&[], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;
        assert_eq!(
            project_windows(cx),
            vec![vec![("project file".to_owned(), false)]]
        );
    }

    #[gpui::test]
    async fn test_tab_opened_in_a_window_that_is_still_restoring_is_kept(cx: &mut TestAppContext) {
        let (_app_state, project_window) =
            start_with_a_project_window_that_is_still_restoring(cx).await;
        open_tab_with_text(project_window, "opened meanwhile", cx);
        cx.run_until_parked();

        let mut texts = project_windows(cx)
            .into_iter()
            .flatten()
            .map(|(text, _)| text)
            .collect::<Vec<_>>();
        texts.sort();
        assert_eq!(texts, vec!["opened meanwhile", "project file"]);
    }

    #[gpui::test]
    async fn test_plain_start_does_not_keep_tabs_opened_while_its_window_is_restoring(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_session_with_a_project_tab(cx).await;
        let restore = cx.spawn({
            let app_state = app_state.clone();
            async move |mut cx| crate::restore_or_create_workspace(app_state, &mut cx).await
        });
        run_until_a_window_opens(cx);
        let project_window = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        open_tab_with_text(project_window, "opened meanwhile", cx);
        restore.await.unwrap();
        cx.run_until_parked();

        assert_eq!(
            project_windows(cx),
            vec![vec![("project file".to_owned(), false)]]
        );
    }

    #[gpui::test]
    async fn test_tab_opened_in_a_window_without_folders_that_is_still_restoring_is_kept(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_session_without_folders(cx).await;
        let window = start_until_a_window_is_restoring(&app_state, cx).await;
        assert_eq!(window_contents(window.into(), cx), (Vec::new(), Vec::new()));
        open_tab_with_text(window, "opened meanwhile", cx);
        cx.run_until_parked();

        let mut texts = window_contents(window.into(), cx)
            .1
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>();
        texts.sort();
        assert_eq!(texts, vec!["UNSAVED", "opened meanwhile"]);
    }

    #[gpui::test]
    async fn test_tab_in_use_in_a_window_that_is_still_restoring_stays_active(
        cx: &mut TestAppContext,
    ) {
        let (_app_state, project_window) =
            start_with_a_project_window_that_is_still_restoring(cx).await;
        open_tab_with_text(project_window, "in use", cx);
        open_tab_with_text(project_window, "opened later", cx);
        project_window
            .update(cx, |multi_workspace, window, cx| {
                let pane = multi_workspace.workspace().read(cx).active_pane().clone();
                pane.update(cx, |pane, cx| pane.activate_item(0, true, true, window, cx));
            })
            .unwrap();
        cx.run_until_parked();

        let tabs = project_windows(cx)
            .into_iter()
            .flatten()
            .map(|(text, _)| text)
            .collect::<Vec<_>>();
        assert_eq!(tabs, vec!["in use", "opened later", "project file"]);
        let active_tab = project_window
            .read_with(cx, |multi_workspace, cx| {
                let active_editor = multi_workspace
                    .workspace()
                    .read(cx)
                    .active_item_as::<Editor>(cx)?;
                Some(active_editor.read(cx).text(cx))
            })
            .unwrap();
        assert_eq!(active_tab.as_deref(), Some("in use"));
    }

    #[gpui::test(iterations = 10)]
    async fn test_file_requested_in_a_window_that_is_still_restoring_gets_one_tab(
        cx: &mut TestAppContext,
    ) {
        let (app_state, _) = start_with_a_project_window_that_is_still_restoring(cx).await;
        let (request, _cli) =
            cli_request(&[path!("/project/file.txt")], cli::OpenBehavior::Default);
        cx.update(|cx| crate::handle_open_request(request, app_state.clone(), cx));
        cx.run_until_parked();

        assert_eq!(
            project_windows(cx),
            vec![vec![("project file".to_owned(), false)]]
        );
    }

    #[gpui::test]
    async fn test_window_whose_restore_was_cancelled_is_saved_as_it_is(cx: &mut TestAppContext) {
        let app_state = save_session_with_a_project_tab(cx).await;
        let saved = crate::restorable_workspaces(&mut cx.to_async(), &app_state)
            .await
            .unwrap()
            .expect("the session should have a saved workspace")
            .remove(0)
            .active_workspace;
        let opening =
            cx.update(|cx| workspace::open_saved_workspace(&saved, app_state.clone(), true, cx));
        run_until_a_window_opens(cx);
        let window = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        let is_restoring = |cx: &TestAppContext| {
            window
                .read_with(cx, |multi_workspace, cx| {
                    multi_workspace.workspace().read(cx).is_restoring()
                })
                .unwrap()
        };
        assert!(is_restoring(cx));

        drop(opening);
        cx.run_until_parked();
        assert!(!is_restoring(cx));

        quit_without_finishing_restores(cx).await;
        open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await;
        assert_eq!(project_windows(cx), vec![Vec::new()]);
    }

    #[gpui::test(iterations = 20)]
    async fn test_file_requested_in_a_window_that_is_still_restoring_leaves_pinned_tabs_in_place(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({
                    "project": { "file.txt": "project file", "second.txt": "second" },
                    "outside.txt": "outside",
                }),
            )
            .await;
        let window = open_test_workspace_paths(
            vec![
                PathBuf::from(path!("/project")),
                PathBuf::from(path!("/project/file.txt")),
                PathBuf::from(path!("/project/second.txt")),
            ],
            app_state.clone(),
            cx,
        )
        .await
        .window;
        let tabs_and_pinned_count = |window: WindowHandle<MultiWorkspace>, cx: &TestAppContext| {
            window
                .read_with(cx, |multi_workspace, cx| {
                    let pane = multi_workspace.workspace().read(cx).active_pane().read(cx);
                    let tabs = pane
                        .items()
                        .filter_map(|item| item.downcast::<Editor>())
                        .map(|editor| editor.read(cx).text(cx))
                        .collect::<Vec<_>>();
                    (tabs, pane.pinned_count())
                })
                .unwrap()
        };
        window
            .update(cx, |multi_workspace, _, cx| {
                let pane = multi_workspace.workspace().read(cx).active_pane().clone();
                pane.update(cx, |pane, _| pane.set_pinned_count(1));
            })
            .unwrap();
        cx.run_until_parked();
        let saved_tabs = tabs_and_pinned_count(window, cx);
        assert_eq!(saved_tabs.0.len(), 2);
        let pinned_file = if saved_tabs.0[0] == "project file" {
            path!("/project/file.txt")
        } else {
            path!("/project/second.txt")
        };
        restart_startup_test_session(&app_state, cx).await;

        let project_window = start_until_the_project_window_is_restoring(&app_state, cx).await;
        let (request, _cli) = cli_request(&[pinned_file], cli::OpenBehavior::Default);
        cx.update(|cx| crate::handle_open_request(request, app_state.clone(), cx));
        cx.run_until_parked();

        assert_eq!(tabs_and_pinned_count(project_window, cx), saved_tabs);
    }

    #[gpui::test]
    async fn test_quitting_while_a_window_is_still_restoring_keeps_what_was_made_in_it(
        cx: &mut TestAppContext,
    ) {
        let (app_state, project_window) =
            start_with_a_project_window_that_is_still_restoring(cx).await;
        project_window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let project = workspace.project().clone();
                    let buffer = project.update(cx, |project, cx| {
                        project.create_local_buffer("", None, false, cx)
                    });
                    let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project), window, cx));
                    editor.update(cx, |editor, cx| editor.insert("new draft", window, cx));
                    workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
                })
            })
            .unwrap();
        quit_without_finishing_restores(cx).await;
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_request(&[], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;
        assert_eq!(
            project_windows(cx),
            vec![vec![
                ("new draft".to_owned(), true),
                ("project file".to_owned(), false)
            ]]
        );
    }

    #[gpui::test(iterations = 30)]
    async fn test_draft_made_in_a_window_that_is_still_restoring_is_kept_without_another_save(
        cx: &mut TestAppContext,
    ) {
        let (app_state, project_window) =
            start_with_a_project_window_that_is_still_restoring(cx).await;
        project_window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let project = workspace.project().clone();
                    let buffer = project.update(cx, |project, cx| {
                        project.create_local_buffer("", None, false, cx)
                    });
                    let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project), window, cx));
                    editor.update(cx, |editor, cx| editor.insert("new draft", window, cx));
                    workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
                })
            })
            .unwrap();
        cx.run_until_parked();
        for window in cx.windows() {
            VisualTestContext::from_window(window, cx).deactivate_window();
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
        }
        cx.run_until_parked();
        restart_startup_test_session(&app_state, cx).await;

        let (request, _cli) = cli_request(&[], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;
        let drafts = project_windows(cx)
            .into_iter()
            .flatten()
            .filter(|(_, is_dirty)| *is_dirty)
            .collect::<Vec<_>>();
        assert_eq!(drafts, vec![("new draft".to_owned(), true)]);
    }

    async fn quit_without_finishing_restores(cx: &mut TestAppContext) {
        let mut flushes = Vec::new();
        for window in cx.windows() {
            let window = window.downcast::<MultiWorkspace>().unwrap();
            flushes.extend(
                window
                    .update(cx, |multi_workspace, window, cx| {
                        let mut flushes = multi_workspace
                            .workspaces()
                            .map(|workspace| {
                                workspace.update(cx, |workspace, cx| {
                                    workspace.flush_serialization(window, cx)
                                })
                            })
                            .collect::<Vec<_>>();
                        flushes.push(multi_workspace.flush_serialization(cx));
                        window.remove_window();
                        flushes
                    })
                    .unwrap(),
            );
        }
        futures::future::join_all(flushes).await;
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_startup_request_for_more_folders_than_a_saved_window_restores_that_window(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let (request, _cli) = cli_request(
            &[path!("/new"), path!("/project")],
            cli::OpenBehavior::AlwaysNew,
        );
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                (
                    vec![
                        PathBuf::from(path!("/new")),
                        PathBuf::from(path!("/project"))
                    ],
                    Vec::new()
                ),
                other_window(),
                project_window_with(&[("project draft", true)]),
            ]
        );
    }

    fn project_file_link() -> String {
        format!("file://{}", urlencoding::encode(path!("/project/file.txt")))
    }

    fn project_file_window() -> (Vec<PathBuf>, Vec<(String, bool)>) {
        (
            vec![PathBuf::from(path!("/project/file.txt"))],
            vec![("project file".to_owned(), false)],
        )
    }

    #[gpui::test]
    async fn test_startup_file_request_from_a_terminal_opens_in_its_own_window_with_its_environment(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let (request, _cli) =
            terminal_cli_request(&[path!("/project/file.txt")], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![
                other_window(),
                project_window_with(&[("project draft", true)]),
                project_file_window(),
            ]
        );
        assert_eq!(
            cli_environment_of(path!("/project/file.txt"), cx),
            Some("cli".to_owned())
        );
        assert_eq!(cli_environment_of(path!("/project"), cx), None);
        assert_eq!(
            active_window_roots(cx),
            vec![PathBuf::from(path!("/project/file.txt"))]
        );
    }

    #[gpui::test]
    async fn test_startup_file_request_restores_local_windows_only(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        server_cx.update(|cx| {
            release_channel::init(Version::new(0, 0, 0), cx);
            HeadlessProject::init(cx);
        });
        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs.insert_tree(path!("/remote"), json!({})).await;
        let (connection_options, server_session, connect_guard) =
            RemoteClient::fake_server(cx, server_cx);
        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs,
                    http_client: Arc::new(BlockedHttpClient),
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
                    languages: Arc::new(LanguageRegistry::new(cx.background_executor().clone())),
                    extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });
        drop(connect_guard);
        recent_projects::open_remote_project(
            connection_options,
            vec![PathBuf::from(path!("/remote"))],
            app_state.clone(),
            OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/"),
                json!({ "project": { "file.txt": "project file" } }),
            )
            .await;
        open_test_workspace_paths(
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            cx,
        )
        .await;
        restart_startup_test_session(&app_state, cx).await;
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
        let saved = crate::restorable_workspaces(&mut cx.to_async(), &app_state)
            .await
            .unwrap()
            .expect("the session should have saved workspaces");
        assert_eq!(saved.len(), 2);

        let (request, _cli) =
            cli_request(&[path!("/project/file.txt")], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;

        assert_eq!(
            startup_windows(cx),
            vec![project_window_with(&[("project file", false)])]
        );
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    async fn test_startup_stops_holding_later_requests_behind_a_silent_cli(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_startup_test(cx).await;
        let (cli_requests, cli_receiver) = mpsc::unbounded::<cli::CliRequest>();
        let request = OpenRequest {
            kind: Some(OpenRequestKind::CliConnection((
                cli_receiver,
                Box::new(IgnoredCliResponses),
            ))),
            ..OpenRequest::default()
        };
        let (end_the_wait, wait_ended) = futures::channel::oneshot::channel::<()>();
        let mut ready = cx.update(|cx| {
            crate::open_startup_request(
                request,
                app_state.clone(),
                async move {
                    wait_ended.await.ok();
                },
                cx,
            )
        });
        cx.run_until_parked();
        assert!((&mut ready).now_or_never().is_none());

        end_the_wait.send(()).unwrap();
        ready.await;
        drop(cli_requests);
    }

    #[gpui::test]
    async fn test_startup_cli_request_that_comes_too_late_opens_without_the_session(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let (cli_requests, cli_receiver) = mpsc::unbounded::<cli::CliRequest>();
        let request = OpenRequest {
            kind: Some(OpenRequestKind::CliConnection((
                cli_receiver,
                Box::new(IgnoredCliResponses),
            ))),
            ..OpenRequest::default()
        };
        cx.update(|cx| {
            crate::open_startup_request(request, app_state.clone(), futures::future::ready(()), cx)
        })
        .await;
        cx.run_until_parked();
        assert_eq!(startup_windows(cx), Vec::new());

        cli_requests
            .unbounded_send(cli_open_request(
                &[path!("/outside.txt")],
                &[],
                cli::OpenBehavior::Default,
                None,
            ))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            startup_windows(cx),
            vec![(
                vec![PathBuf::from(path!("/outside.txt"))],
                vec![("outside".to_owned(), false)]
            )]
        );
    }

    #[gpui::test]
    async fn test_startup_file_request_outside_restored_projects_opens_in_the_front_window(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_project_and_other_session(cx).await;
        let front_window_roots = crate::restorable_workspaces(&mut cx.to_async(), &app_state)
            .await
            .unwrap()
            .expect("the session should have saved workspaces")
            .last()
            .unwrap()
            .active_workspace
            .paths
            .paths()
            .to_vec();
        let (request, _cli) = cli_request(&[path!("/outside.txt")], cli::OpenBehavior::Default);
        open_on_startup(request, &app_state, cx).await;

        let window_with_the_file = startup_windows(cx)
            .into_iter()
            .find(|(_, items)| items.contains(&("outside".to_owned(), false)))
            .unwrap();
        assert_eq!(window_with_the_file.0, front_window_roots);
        assert_eq!(startup_windows(cx).len(), 2);
    }

    #[gpui::test]
    async fn test_startup_folder_request_opens_after_the_session_is_restored(
        cx: &mut TestAppContext,
    ) {
        let app_state = save_session_with_a_project_tab(cx).await;
        let new_window = (vec![PathBuf::from(path!("/new"))], Vec::new());
        let (request, _cli) = cli_request(&[path!("/new")], cli::OpenBehavior::Default);
        let mut ready = cx.update(|cx| {
            crate::open_startup_request(request, app_state.clone(), futures::future::pending(), cx)
        });
        run_until_a_window_opens(cx);
        assert!((&mut ready).now_or_never().is_none());
        assert_eq!(
            startup_windows(cx)
                .into_iter()
                .map(|(roots, _)| roots)
                .collect::<Vec<_>>(),
            vec![vec![PathBuf::from(path!("/project"))]]
        );

        ready.await;
        assert_eq!(
            active_window_roots(cx),
            vec![PathBuf::from(path!("/project"))]
        );
        cx.run_until_parked();
        assert_eq!(
            startup_windows(cx),
            vec![new_window, project_window_with(&[("project file", false)])]
        );
        assert_eq!(active_window_roots(cx), vec![PathBuf::from(path!("/new"))]);
    }

    #[gpui::test]
    async fn test_startup_file_request_restores_the_window_it_opens_in_last(
        cx: &mut TestAppContext,
    ) {
        for file in [path!("/other/note.txt"), path!("/project/file.txt")] {
            let app_state = save_project_and_other_session(cx).await;
            let restored_roots = Rc::new(RefCell::new(Vec::new()));
            let _subscription = cx.update(|cx| {
                let restored_roots = restored_roots.clone();
                cx.observe_new::<MultiWorkspace>(move |multi_workspace, _, cx| {
                    let roots = multi_workspace.workspace().read(cx).root_paths(cx);
                    restored_roots.borrow_mut().push(roots);
                })
            });
            let (request, _cli) = cli_request(&[file], cli::OpenBehavior::Default);
            open_on_startup(request, &app_state, cx).await;

            let restored_roots = restored_roots.borrow();
            assert_eq!(restored_roots.len(), 2);
            assert!(Path::new(file).starts_with(&restored_roots[1][0]));
            for window in cx.windows() {
                cx.update_window(window, |_, window, _| window.remove_window())
                    .unwrap();
            }
            cx.run_until_parked();
        }
    }

    fn has_view_item(cx: &mut App, item_name: &str) -> bool {
        cx.get_menus()
            .expect("reload_keymaps should populate the menu bar")
            .iter()
            .find(|menu| menu.name == "View")
            .expect("expected a View menu")
            .items
            .iter()
            .any(|item| matches!(item, OwnedMenuItem::Action { name, .. } if name == item_name))
    }
}
