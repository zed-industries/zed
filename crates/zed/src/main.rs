// Disable command line from opening on release mode
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod reliability;
mod watcher_debug;
mod zed;

// Ensure the binary name stays in sync with APP_NAME so that the paths used
// at runtime (data dir, config dir, etc.) match what the binary is called.
const _: () = assert!(
    paths::APP_NAME_LOWERCASE
        .as_bytes()
        .eq_ignore_ascii_case(env!("CARGO_BIN_NAME").as_bytes()),
    "paths::APP_NAME_LOWERCASE must match the binary name. \
     Forks: update APP_NAME in crates/paths/src/paths.rs when renaming the binary.",
);

use agent_ui::AgentPanel;
use anyhow::{Context as _, Result};
use clap::Parser;
use cli::FORCE_CLI_MODE_ENV_VAR_NAME;
use client::{Client, ProxySettings, RefreshLlmTokenListener, UserStore, parse_zed_link};
use collab_ui::channel_view::ChannelView;
use collections::HashMap;
use crashes::InitCrashHandler;
use db::kvp::{GlobalKeyValueStore, KeyValueStore};
use editor::Editor;
use extension::ExtensionHostProxy;
use fs::{Fs, RealFs};
use futures::{
    FutureExt, StreamExt,
    channel::{mpsc, oneshot},
    future::{self, FusedFuture, LocalBoxFuture},
};
use git::GitHostingProviderRegistry;
use git_ui::clone::clone_and_open;
use gpui::{
    App, AppContext, Application, AsyncApp, EntityId, QuitMode, Task, TaskExt, UpdateGlobal as _,
    WindowHandle, block_on,
};

use gpui_tokio::Tokio;
use language::LanguageRegistry;
use onboarding::{FIRST_OPEN, show_onboarding_view};
use project_panel::ProjectPanel;
use prompt_store::PromptBuilder;
use remote::RemoteConnectionOptions;
use reqwest_client::ReqwestClient;

use assets::Assets;
use parking_lot::Mutex;
use project::{Project, ProjectGroupKey, trusted_worktrees};
use recent_projects::{RemoteSettings, open_remote_project};
use release_channel::{AppCommitSha, AppVersion, ReleaseChannel};
use session::{AppSession, Session};
use settings::{BaseKeymap, Settings, SettingsStore, watch_config_file};
use smol::future::poll_once;
use std::{
    cell::{Cell, RefCell},
    env,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process,
    rc::Rc,
    sync::{Arc, LazyLock, OnceLock},
    time::{Duration, Instant},
};
use theme::{ActiveTheme, GlobalTheme, ThemeRegistry};
use theme_settings::load_user_theme;
use util::{
    ResultExt, maybe,
    paths::{PathStyle, SanitizedPath},
};
use uuid::Uuid;
use workspace::{
    AppState, MultiWorkspace, PathList, SerializedWorkspaceLocation, SessionWorkspace, Toast,
    WorkspaceSettings, WorkspaceStore,
    notifications::{NotificationId, NotifyResultExt},
    restore_multiworkspace,
};
use zed::{
    OpenListener, OpenRequest, RawOpenRequest, app_menus, build_window_options,
    derive_paths_with_position, edit_prediction_registry, handle_cli_connection,
    handle_cli_request_with_target, handle_keymap_file_changes, initialize_workspace,
    open_paths_with_positions,
};

use crate::zed::{CrashHandler, OpenRequestKind, eager_load_active_theme_and_icon_theme};

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn build_application() -> Application {
    let platform = gpui_platform::current_platform(false);
    if std::env::var("ZED_EXPERIMENTAL_A11Y").as_deref() == Ok("1") {
        Application::with_platform(platform)
    } else {
        Application::new_inaccessible(platform)
    }
}

fn files_not_created_on_launch(errors: HashMap<io::ErrorKind, Vec<&Path>>) {
    let message = "Zed failed to launch";
    let error_details = errors
        .into_iter()
        .flat_map(|(kind, paths)| {
            #[allow(unused_mut)] // for non-unix platforms
            let mut error_kind_details = match paths.len() {
                0 => return None,
                1 => format!(
                    "{kind} when creating directory {:?}",
                    paths.first().expect("match arm checks for a single entry")
                ),
                _many => format!("{kind} when creating directories {paths:?}"),
            };

            #[cfg(unix)]
            {
                if kind == io::ErrorKind::PermissionDenied {
                    error_kind_details.push_str("\n\nConsider using chown and chmod tools for altering the directories permissions if your user has corresponding rights.\
                        \nFor example, `sudo chown $(whoami):staff ~/.config` and `chmod +uwrx ~/.config`");
                }
            }

            Some(error_kind_details)
        })
        .collect::<Vec<_>>().join("\n\n");

    eprintln!("{message}: {error_details}");
    build_application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            let open_window = cx.open_window(gpui::WindowOptions::default(), |_, cx| {
                cx.new(|_| gpui::Empty)
            });
            cx.spawn(async move |cx| {
                if let Ok(window) = open_window.await {
                    window
                        .update(cx, |_, window, cx| {
                            let response = window.prompt(
                                gpui::PromptLevel::Critical,
                                &message,
                                Some(&error_details),
                                &["Exit"],
                                cx,
                            );

                            cx.spawn_in(window, async move |_, cx| {
                                response.await?;
                                cx.update(|_, cx| cx.quit())
                            })
                            .detach_and_log_err(cx);
                        })
                        .log_err();
                } else {
                    fail_to_open_window_async(anyhow::anyhow!("{message}: {error_details}"), cx)
                }
            })
            .detach();
        })
}

fn fail_to_open_window_async(e: anyhow::Error, cx: &mut AsyncApp) {
    cx.update(|cx| fail_to_open_window(e, cx));
}

fn fail_to_open_window(e: anyhow::Error, _cx: &mut App) {
    eprintln!(
        "Zed failed to open a window: {e:?}. See https://zed.dev/docs/linux for troubleshooting steps."
    );
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        process::exit(1);
    }

    // Maybe unify this with gpui::platform::linux::platform::ResultExt::notify_err(..)?
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        use ashpd::desktop::notification::{Notification, NotificationProxy, Priority};
        _cx.spawn(async move |_cx| {
            let Ok(proxy) = NotificationProxy::new().await else {
                process::exit(1);
            };

            let notification_id = "dev.zed.Oops";
            proxy
                .add_notification(
                    notification_id,
                    Notification::new("Zed failed to launch")
                        .body(Some(
                            format!(
                                "{e:?}. See https://zed.dev/docs/linux for troubleshooting steps."
                            )
                            .as_str(),
                        ))
                        .priority(Priority::High)
                        .icon(ashpd::desktop::Icon::with_names(&[
                            "dialog-question-symbolic",
                        ])),
                )
                .await
                .ok();

            process::exit(1);
        })
        .detach();
    }
}
static STARTUP_TIME: OnceLock<Instant> = OnceLock::new();

fn main() {
    STARTUP_TIME.get_or_init(|| Instant::now());

    // If this process was re-executed as a Linux sandbox helper, run that mode
    // without returning. Must run before argument parsing: the wrapped command's
    // args are appended verbatim and would otherwise be misinterpreted as Zed's
    // own arguments.
    sandbox::run_sandbox_launcher_if_invoked();
    #[cfg(target_os = "linux")]
    sandbox_linux::run_hidden_entrypoint_if_invoked();

    #[cfg(unix)]
    util::prevent_root_execution();

    let args = Args::parse();

    // `zed --askpass` Makes zed operate in nc/netcat mode for use with askpass
    #[cfg(not(target_os = "windows"))]
    if let Some(socket) = &args.askpass {
        askpass::main(socket);
        return;
    }

    // `zed --crash-handler` Makes zed operate in minidump crash handler mode
    if let Some(socket) = &args.crash_handler {
        crashes::crash_server(socket.as_path(), paths::logs_dir().clone());
        return;
    }

    #[cfg(target_os = "windows")]
    if args.record_etw_trace {
        let Some(etw_socket) = args.etw_socket else {
            eprintln!("--etw-socket is required for --record-etw-trace");
            process::exit(1);
        };

        if let Err(error) = etw_tracing::record_etw_trace(args.etw_zed_pid, &etw_socket) {
            eprintln!("ETW trace recording failed: {error:#}");
            process::exit(1);
        }
        return;
    }

    #[cfg(all(not(debug_assertions), target_os = "windows"))]
    unsafe {
        use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};

        if args.foreground {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }

    // `zed --printenv` Outputs environment variables as JSON to stdout
    if args.printenv {
        util::shell_env::print_env();
        return;
    }

    if args.dump_all_actions {
        dump_all_gpui_actions();
        return;
    }

    let restart_arguments = if let Some(directory) = args.user_data_dir.as_deref() {
        let directory = paths::set_custom_data_dir(directory);
        vec![
            std::ffi::OsString::from("--user-data-dir"),
            directory.as_os_str().to_owned(),
        ]
    } else {
        Vec::new()
    };

    #[cfg(target_os = "windows")]
    match util::get_zed_cli_path() {
        Ok(path) => askpass::set_askpass_program(path),
        Err(err) => {
            eprintln!("Error: {}", err);
            if std::option_env!("ZED_BUNDLE").is_some() {
                process::exit(1);
            }
        }
    }

    let file_errors = init_paths();
    if !file_errors.is_empty() {
        files_not_created_on_launch(file_errors);
        return;
    }

    zlog::init();

    if stdout_is_a_pty() {
        zlog::init_output_stdout();
    } else {
        let result = zlog::init_output_file(paths::log_file(), Some(paths::old_log_file()));
        if let Err(err) = result {
            eprintln!("Could not open log file: {}... Defaulting to stdout", err);
            zlog::init_output_stdout();
        };
    }
    ztracing::init();

    #[cfg(unix)]
    util::increase_open_file_limit().log_err();

    let version = option_env!("ZED_BUILD_ID");
    let app_commit_sha =
        option_env!("ZED_COMMIT_SHA").map(|commit_sha| AppCommitSha::new(commit_sha.to_string()));
    let app_version = AppVersion::load(env!("CARGO_PKG_VERSION"), version, app_commit_sha.clone());

    if args.system_specs {
        let system_specs = system_specs::SystemSpecs::new_stateless(
            app_version,
            app_commit_sha,
            *release_channel::RELEASE_CHANNEL,
            client::telemetry::guessed_os_name(),
            client::telemetry::os_version(),
        );
        println!("Zed System Specs (from CLI):\n{}", system_specs);
        return;
    }

    rayon::ThreadPoolBuilder::new()
        .num_threads(std::thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2)))
        .stack_size(10 * 1024 * 1024)
        .thread_name(|ix| format!("RayonWorker{}", ix))
        .build_global()
        .unwrap();

    log::info!(
        "========== starting zed version {}, sha {} ==========",
        app_version,
        app_commit_sha
            .as_ref()
            .map(|sha| sha.short())
            .as_deref()
            .unwrap_or("unknown"),
    );

    #[cfg(windows)]
    check_for_conpty_dll();

    let app = build_application()
        .with_assets(Assets)
        .with_restart_arguments(restart_arguments);

    let app_db = db::AppDatabase::new();
    let system_id = app.background_executor().spawn(system_id());
    let installation_id = app
        .background_executor()
        .spawn(installation_id(KeyValueStore::from_app_db(&app_db)));
    let background_executor = app.background_executor();

    let (open_listener, mut open_rx) = OpenListener::new();

    let failed_single_instance_check = if *zed_env_vars::ZED_STATELESS
        || *release_channel::RELEASE_CHANNEL == ReleaseChannel::Dev
    {
        false
    } else {
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        {
            crate::zed::listen_for_cli_connections(open_listener.clone()).is_err()
        }

        #[cfg(target_os = "windows")]
        {
            !crate::zed::windows_only_instance::handle_single_instance(open_listener.clone(), &args)
        }

        #[cfg(target_os = "macos")]
        {
            use zed::mac_only_instance::*;
            ensure_only_instance() != IsOnlyInstance::Yes
        }
    };
    if failed_single_instance_check {
        println!("zed is already running");
        return;
    }

    let session_id = Uuid::new_v4().to_string();
    let session = app.background_executor().spawn(Session::new(
        session_id.clone(),
        KeyValueStore::from_app_db(&app_db),
    ));

    let should_install_crash_handler =
        client::telemetry::should_install_crash_handler(*release_channel::RELEASE_CHANNEL);

    let crash_handler = if should_install_crash_handler {
        Some(
            app.background_executor().spawn(crashes::init(
                InitCrashHandler {
                    session_id,
                    // strip the build and channel information from the version string, we send them separately
                    zed_version: semver::Version::new(
                        app_version.major,
                        app_version.minor,
                        app_version.patch,
                    )
                    .to_string(),
                    binary: "zed".to_string(),
                    release_channel: release_channel::RELEASE_CHANNEL_NAME.clone(),
                    commit_sha: app_commit_sha
                        .as_ref()
                        .map(|sha| sha.full())
                        .unwrap_or_else(|| "no sha".to_owned()),
                },
                {
                    let background_executor1 = app.background_executor();
                    move |task| {
                        background_executor1.spawn(task).detach();
                    }
                },
                |pid| paths::temp_dir().join(format!("zed-crash-handler-{pid}")),
                move |duration| background_executor.timer(duration),
            )),
        )
    } else {
        crashes::force_backtrace();
        None
    };

    let git_hosting_provider_registry = Arc::new(GitHostingProviderRegistry::new());
    let git_binary_path =
        if cfg!(target_os = "macos") && option_env!("ZED_BUNDLE").as_deref() == Some("true") {
            app.path_for_auxiliary_executable("git")
                .context("could not find git binary path")
                .log_err()
        } else {
            None
        };
    if let Some(git_binary_path) = &git_binary_path {
        log::info!("Using git binary path: {:?}", git_binary_path);
    }

    let fs = RealFs::new(git_binary_path, app.background_executor());
    let (user_keymap_file_rx, user_keymap_watcher) = watch_config_file(
        &app.background_executor(),
        fs.clone(),
        paths::keymap_file().clone(),
    );

    let shell_env_loaded = if !stdout_is_a_pty() {
        app.background_executor().spawn(async {
            #[cfg(unix)]
            util::load_login_shell_environment().await.log_err();
        })
    } else {
        gpui::Task::ready(())
    };

    app.on_open_urls({
        let open_listener = open_listener.clone();
        move |urls| {
            open_listener.open(RawOpenRequest {
                urls,
                diff_paths: Vec::new(),
                ..Default::default()
            })
        }
    });
    app.on_reopen(move |cx| {
        if let Some(app_state) = AppState::try_global(cx) {
            cx.spawn({
                async move |cx| {
                    if let Err(e) = restore_or_create_workspace(app_state, cx).await {
                        fail_to_open_window_async(e, cx)
                    }
                }
            })
            .detach();
        }
    });

    app.run(move |cx| {
        cx.set_global(app_db);
        let db_trusted_paths = match workspace::WorkspaceDb::global(cx).fetch_trusted_worktrees() {
            Ok(trusted_paths) => trusted_paths,
            Err(e) => {
                log::error!("Failed to do initial trusted worktrees fetch: {e:#}");
                HashMap::default()
            }
        };
        trusted_worktrees::init(db_trusted_paths, cx);
        menu::init();
        zed_actions::init();

        release_channel::init(app_version, cx);
        let release_channel = ReleaseChannel::global(cx);
        cx.set_app_identity(release_channel.app_id(), release_channel.display_name());
        gpui_tokio::init(cx);
        if let Some(app_commit_sha) = app_commit_sha {
            AppCommitSha::set_global(app_commit_sha, cx);
        }
        settings::init(cx);
        zlog_settings::init(cx);
        zed::watch_settings_files(fs.clone(), cx);
        handle_keymap_file_changes(user_keymap_file_rx, user_keymap_watcher, cx);

        let user_agent = format!(
            "Zed/{} ({}; {})",
            AppVersion::global(cx),
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        let proxy_url = ProxySettings::get_global(cx).proxy_url();
        let http = {
            let _guard = Tokio::handle(cx).enter();

            ReqwestClient::proxy_and_user_agent(proxy_url, &user_agent)
                .expect("could not start HTTP client")
        };
        cx.set_http_client(Arc::new(http));

        <dyn Fs>::set_global(fs.clone(), cx);

        GitHostingProviderRegistry::set_global(git_hosting_provider_registry, cx);
        git_hosting_providers::init(cx);

        OpenListener::set_global(cx, open_listener.clone());

        extension::init(cx);
        let extension_host_proxy = ExtensionHostProxy::global(cx);

        let client = Client::production(cx);
        cx.set_http_client(client.http_client());
        let mut languages = LanguageRegistry::new(cx.background_executor().clone());
        languages.set_language_server_download_dir(paths::languages_dir().clone());
        let languages = Arc::new(languages);
        cx.set_global(managed_resources::ShellEnvironmentLoaded(
            shell_env_loaded.shared(),
        ));
        ui::observe_scrollbar_settings::<SettingsStore>(cx);

        let managed_resources = AppState::create_managed_resources(fs.clone(), cx);

        debug_adapter_extension::init(extension_host_proxy.clone(), cx);
        languages::init(languages.clone(), fs.clone(), managed_resources.clone(), cx);
        let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));
        let workspace_store = cx.new(|cx| WorkspaceStore::new(client.clone(), cx));

        language_extension::init(
            language_extension::LspAccess::ViaWorkspaces({
                let workspace_store = workspace_store.clone();
                Arc::new(move |cx: &mut App| {
                    workspace_store.update(cx, |workspace_store, cx| {
                        Ok(workspace_store
                            .workspaces()
                            .filter_map(|weak| weak.upgrade())
                            .map(|workspace: gpui::Entity<workspace::Workspace>| {
                                workspace.read(cx).project().read(cx).lsp_store()
                            })
                            .collect())
                    })
                })
            }),
            extension_host_proxy.clone(),
            languages.clone(),
        );

        Client::set_global(client.clone(), cx);

        zed::init(cx);
        #[cfg(target_os = "macos")]
        zed::move_to_applications::init(cx);
        project::Project::init(&client, cx);
        debugger_ui::init(cx);
        debugger_tools::init(cx);
        client::init(&client, cx);
        feature_flags::FeatureFlagStore::init(cx);

        let system_id = cx.foreground_executor().block_on(system_id).ok();
        let installation_id = cx.foreground_executor().block_on(installation_id).ok();
        let session = cx.foreground_executor().block_on(session);

        let telemetry = client.telemetry();
        telemetry.start(
            system_id.as_ref().map(|id| id.to_string()),
            installation_id.as_ref().map(|id| id.to_string()),
            session.id().to_owned(),
            cx,
        );
        cx.subscribe(&user_store, {
            let telemetry = telemetry.clone();
            move |_, evt: &client::user::Event, cx| match evt {
                client::user::Event::PrivateUserInfoUpdated => {
                    if let Some(crash_client) = cx.try_global::<CrashHandler>() {
                        crashes::set_user_info(
                            &crash_client.0,
                            crashes::UserInfo {
                                metrics_id: telemetry.metrics_id().map(|s| s.to_string()),
                                is_staff: telemetry.is_staff(),
                            },
                        );
                    }
                }
                _ => {}
            }
        })
        .detach();

        let is_new_install = matches!(&installation_id, Some(IdType::New(_)));

        // We should rename these in the future to `first app open`, `first app open for release channel`, and `app open`
        if let (Some(system_id), Some(installation_id)) = (&system_id, &installation_id) {
            match (&system_id, &installation_id) {
                (IdType::New(_), IdType::New(_)) => {
                    telemetry::event!("App First Opened");
                    telemetry::event!("App First Opened For Release Channel");
                }
                (IdType::Existing(_), IdType::New(_)) => {
                    telemetry::event!("App First Opened For Release Channel");
                }
                (_, IdType::Existing(_)) => {
                    telemetry::event!("App Opened");
                }
            }
        }
        let app_session = cx.new(|cx| AppSession::new(session, cx));

        let app_state = Arc::new(AppState {
            managed_resources,
            languages,
            client: client.clone(),
            user_store,
            fs: fs.clone(),
            build_window_options,
            workspace_store,
            session: app_session,
        });
        AppState::set_global(app_state.clone(), cx);

        watcher_debug::init(app_state.clone(), cx);
        auto_update::init(client.clone(), cx);
        dap_adapters::init(cx);
        auto_update_ui::init(cx);
        reliability::init(client.clone(), app_state.workspace_store.clone(), cx);
        extension_host::init(
            extension_host_proxy.clone(),
            app_state.fs.clone(),
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            cx,
        );

        theme_settings::init(theme::LoadThemes::All(Box::new(Assets)), cx);
        eager_load_active_theme_and_icon_theme(fs.clone(), cx);
        theme_extension::init(
            extension_host_proxy,
            ThemeRegistry::global(cx),
            cx.background_executor().clone(),
        );
        command_palette::init(cx);
        let copilot_chat_configuration = copilot_chat::CopilotChatConfiguration {
            enterprise_uri: settings::CopilotSettings::get_global(cx)
                .enterprise_uri
                .clone(),
        };
        let credentials_provider = zed_credentials_provider::global(cx);
        copilot_chat::init(
            app_state.client.http_client(),
            credentials_provider,
            copilot_chat_configuration,
            cx,
        );

        copilot_ui::init(&app_state, cx);
        language_model::init(cx);
        RefreshLlmTokenListener::register(
            app_state.client.clone(),
            app_state.user_store.clone(),
            cx,
        );
        language_models::init(app_state.user_store.clone(), app_state.client.clone(), cx);
        acp_tools::init(cx);
        zed::telemetry_log::init(cx);
        zed::remote_debug::init(cx);
        edit_prediction_ui::init(cx);
        web_search::init(cx);
        web_search_providers::init(app_state.client.clone(), app_state.user_store.clone(), cx);
        snippet_provider::init(cx);
        edit_prediction_registry::init(app_state.client.clone(), app_state.user_store.clone(), cx);
        let prompt_builder = PromptBuilder::load(app_state.fs.clone(), stdout_is_a_pty(), cx);
        project::AgentRegistryStore::init_global(
            cx,
            app_state.fs.clone(),
            app_state.client.http_client(),
        );
        agent_ui::init(
            app_state.fs.clone(),
            prompt_builder,
            app_state.languages.clone(),
            is_new_install,
            false,
            cx,
        );
        zed::watch_user_agents_md(app_state.fs.clone(), cx);

        repl::init(app_state.fs.clone(), cx);
        recent_projects::init(cx);
        dev_container::init(cx);

        load_embedded_fonts(cx);
        #[cfg(target_os = "linux")]
        prewarm_fonts(cx);

        editor::init(cx);
        image_viewer::init(cx);
        repl::notebook::init(cx);
        diagnostics::init(cx);

        audio::init(cx);
        workspace::init(app_state.clone(), cx);
        ui_prompt::init(cx);

        go_to_line::init(cx);
        file_finder::init(cx);
        tab_switcher::init(cx);
        outline::init(cx);
        call_hierarchy::init(cx);
        project_bookmarks::init(cx);
        project_symbols::init(cx);
        project_panel::init(cx);
        outline_panel::init(cx);
        tasks_ui::init(cx);
        snippets_ui::init(cx);
        channel::init(&app_state.client, app_state.user_store.clone(), cx);
        search::init(cx);
        lsp_locations::init(cx);
        cx.set_global(workspace::PaneSearchBarCallbacks {
            setup_search_bar: |languages, toolbar, window, cx| {
                let search_bar = cx.new(|cx| search::BufferSearchBar::new(languages, window, cx));
                toolbar.update(cx, |toolbar, cx| {
                    toolbar.add_item(search_bar, window, cx);
                });
            },
            wrap_div_with_search_actions: search::buffer_search::register_pane_search_actions,
        });
        vim::init(cx);
        terminal_view::init(cx);
        journal::init(app_state.clone(), cx);
        encoding_selector::init(cx);
        language_selector::init(cx);
        line_ending_selector::init(cx);
        lsp_command_selector::init(cx);
        toolchain_selector::init(cx);
        theme_selector::init(cx);
        settings_profile_selector::init(cx);
        language_tools::init(cx);
        call::init(app_state.client.clone(), app_state.user_store.clone(), cx);
        notifications::init(app_state.client.clone(), app_state.user_store.clone(), cx);
        collab_ui::init(&app_state, cx);
        git_ui::init(cx);
        feedback::init(cx);
        markdown_preview::init(cx);
        tabular_data_preview::init(cx);
        svg_preview::init(cx);
        onboarding::init(cx);
        settings_ui::init(cx);
        keymap_editor::init(cx);
        extensions_ui::init(cx);
        edit_prediction::init(cx);
        inspector_ui::init(app_state.clone(), cx);
        json_schema_store::init(cx);
        miniprofiler_ui::init(*STARTUP_TIME.get().unwrap(), cx);
        which_key::init(cx);
        #[cfg(target_os = "windows")]
        etw_tracing::init(cx);

        cx.observe_global::<SettingsStore>({
            let http = app_state.client.http_client();
            let client = app_state.client.clone();
            move |cx| {
                for &mut window in cx.windows().iter_mut() {
                    let background_appearance = cx.theme().window_background_appearance();
                    window
                        .update(cx, |_, window, _| {
                            window.set_background_appearance(background_appearance)
                        })
                        .ok();
                }

                cx.set_text_rendering_mode(
                    match WorkspaceSettings::get_global(cx).text_rendering_mode {
                        settings::TextRenderingMode::PlatformDefault => {
                            gpui::TextRenderingMode::PlatformDefault
                        }
                        settings::TextRenderingMode::Subpixel => gpui::TextRenderingMode::Subpixel,
                        settings::TextRenderingMode::Grayscale => {
                            gpui::TextRenderingMode::Grayscale
                        }
                    },
                );

                let new_host = &client::ClientSettings::get_global(cx).server_url;
                if &http.base_url() != new_host {
                    http.set_base_url(new_host);
                    if client.status().borrow().is_connected() {
                        client.reconnect(&cx.to_async());
                    }
                }
            }
        })
        .detach();
        app_state.languages.set_theme(cx.theme().clone());
        cx.observe_global::<GlobalTheme>({
            let languages = app_state.languages.clone();
            move |cx| {
                languages.set_theme(cx.theme().clone());
            }
        })
        .detach();
        telemetry::event!(
            "Settings Changed",
            setting = "theme",
            value = cx.theme().name.to_string()
        );
        telemetry::event!(
            "Settings Changed",
            setting = "keymap",
            value = BaseKeymap::get_global(cx).to_string()
        );
        telemetry.flush_events().detach();

        let fs = app_state.fs.clone();
        load_user_themes_in_background(fs.clone(), cx);
        watch_themes(fs.clone(), cx);
        #[cfg(debug_assertions)]
        watch_languages(fs.clone(), app_state.languages.clone(), cx);

        let menus = app_menus(cx);
        cx.set_menus(menus);

        if let Some(mut crash_handler) = crash_handler {
            let crash_handler2 = block_on(poll_once(&mut crash_handler));
            match crash_handler2 {
                Some(crash_handler) => {
                    cx.set_global(CrashHandler(crash_handler));
                }
                None => {
                    cx.spawn(async move |cx| {
                        let client1 = crash_handler.await;
                        cx.update(|cx| {
                            cx.set_global(CrashHandler(client1));
                        });
                    })
                    .detach();
                }
            }
        }

        initialize_workspace(app_state.clone(), cx);

        cx.activate(true);

        cx.spawn({
            let client = app_state.client.clone();
            async move |cx| authenticate(client, cx).await
        })
        .detach_and_log_err(cx);

        let urls: Vec<_> = args
            .paths_or_urls
            .iter()
            .map(|arg| parse_url_arg(arg, cx))
            .collect();

        // Check if any diff paths are directories to determine diff_all mode
        let diff_all_mode = args
            .diff
            .chunks(2)
            .any(|pair| Path::new(&pair[0]).is_dir() || Path::new(&pair[1]).is_dir());

        let diff_paths: Vec<[String; 2]> = args
            .diff
            .chunks(2)
            .map(|chunk| [chunk[0].clone(), chunk[1].clone()])
            .collect();

        #[cfg(target_os = "windows")]
        let wsl = args.wsl;
        #[cfg(not(target_os = "windows"))]
        let wsl = None;

        if !urls.is_empty() || !diff_paths.is_empty() {
            open_listener.open(RawOpenRequest {
                urls,
                diff_paths,
                wsl,
                diff_all: diff_all_mode,
                dev_container: args.dev_container,
                ..Default::default()
            })
        }

        let (current_session_id, last_session_id) = {
            let session = app_state.session.read(cx);
            (
                session.id().to_owned(),
                session.last_session_id().map(|id| id.to_owned()),
            )
        };

        let initial_request = open_rx
            .try_recv()
            .ok()
            .and_then(|request| OpenRequest::parse(request, cx).log_err());
        let runs_full_restore = initial_request
            .as_ref()
            .is_none_or(|request| request.is_focus_app_only());
        let restore_task = match initial_request {
            Some(request) if request.is_focus_app_only() => cx.spawn({
                let app_state = app_state.clone();
                async move |cx| {
                    if let Err(e) = restore_or_create_workspace(app_state, cx).await {
                        fail_to_open_window_async(e, cx)
                    }
                }
            }),
            Some(request) => {
                let restore_wait = cx.background_executor().timer(STARTUP_RESTORE_WAIT);
                open_startup_request(request, app_state.clone(), restore_wait, cx)
            }
            None => cx.spawn({
                let app_state = app_state.clone();
                async move |cx| {
                    if let Err(e) = restore_or_create_workspace(app_state, cx).await {
                        fail_to_open_window_async(e, cx)
                    }
                }
            }),
        };

        let (first_window_tx, first_window_rx) = oneshot::channel::<()>();
        let first_window_tx = Rc::new(RefCell::new(Some(first_window_tx)));
        let _first_window_subscription = cx.observe_new::<MultiWorkspace>(move |_, _, _| {
            if runs_full_restore && let Some(tx) = first_window_tx.borrow_mut().take() {
                tx.send(()).ok();
            }
        });

        let restore_finished = cx.background_spawn(restore_task).shared();

        cx.spawn({
            let db = workspace::WorkspaceDb::global(cx);
            let fs = app_state.fs.clone();
            let restore_finished = restore_finished.clone();
            async move |_cx| {
                restore_finished.await;
                db.garbage_collect_workspaces(
                    fs.as_ref(),
                    &current_session_id,
                    last_session_id.as_deref(),
                )
                .await
            }
        })
        .detach_and_log_err(cx);

        let app_state = app_state.clone();

        component_preview::init(app_state.clone(), cx);

        cx.spawn(async move |cx| {
            let _first_window_subscription = _first_window_subscription;
            let first_window_placed = first_window_rx.shared();
            while let Some(urls) = open_rx.next().await {
                // On a macOS cold launch, `zed <path>` arrives here after startup already
                // began restoring the session, so wait for a restored window to exist before
                // matching. Otherwise this open sees no windows and spawns a redundant one (#61346).
                futures::select_biased! {
                    _ = restore_finished.clone() => {}
                    _ = first_window_placed.clone() => {}
                }
                cx.update(|cx| {
                    if let Some(request) = OpenRequest::parse(urls, cx).log_err() {
                        handle_open_request(request, app_state.clone(), cx);
                    }
                });
            }
        })
        .detach();
    });
}

const STARTUP_RESTORE_WAIT: Duration = Duration::from_secs(5);

#[cfg(test)]
thread_local! {
    static REQUESTED_PROJECT_OPENS_HOOK: RefCell<Option<Rc<dyn Fn() -> futures::future::BoxFuture<'static, ()>>>> = RefCell::new(None);
    static REQUESTED_PROJECT_NEW_HOOK: RefCell<Option<Rc<dyn Fn() -> futures::future::BoxFuture<'static, ()>>>> = RefCell::new(None);
    static FAIL_WORKSPACE_RESTORE_HOOK: Cell<Option<workspace::WorkspaceId>> = const { Cell::new(None) };
    static FAIL_RESTORABLE_WORKSPACES_HOOK: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
pub(crate) struct RequestedProjectOpensHookGuard;

#[cfg(test)]
impl Drop for RequestedProjectOpensHookGuard {
    fn drop(&mut self) {
        REQUESTED_PROJECT_OPENS_HOOK.with(|current| current.borrow_mut().take());
    }
}

#[cfg(test)]
pub(crate) struct RequestedProjectNewHookGuard;

#[cfg(test)]
impl Drop for RequestedProjectNewHookGuard {
    fn drop(&mut self) {
        REQUESTED_PROJECT_NEW_HOOK.with(|current| current.borrow_mut().take());
    }
}

#[cfg(test)]
pub(crate) fn set_requested_project_new_hook(
    hook: impl Fn() -> futures::future::BoxFuture<'static, ()> + 'static,
) -> RequestedProjectNewHookGuard {
    REQUESTED_PROJECT_NEW_HOOK.with(|current| *current.borrow_mut() = Some(Rc::new(hook)));
    RequestedProjectNewHookGuard
}

#[cfg(test)]
pub(crate) struct FailWorkspaceRestoreHookGuard;

#[cfg(test)]
impl Drop for FailWorkspaceRestoreHookGuard {
    fn drop(&mut self) {
        FAIL_WORKSPACE_RESTORE_HOOK.with(|current| current.set(None));
    }
}

#[cfg(test)]
pub(crate) fn fail_workspace_restore_for_test(
    workspace_id: workspace::WorkspaceId,
) -> FailWorkspaceRestoreHookGuard {
    FAIL_WORKSPACE_RESTORE_HOOK.with(|current| current.set(Some(workspace_id)));
    FailWorkspaceRestoreHookGuard
}

#[cfg(test)]
pub(crate) struct FailRestorableWorkspacesHookGuard;

#[cfg(test)]
impl Drop for FailRestorableWorkspacesHookGuard {
    fn drop(&mut self) {
        FAIL_RESTORABLE_WORKSPACES_HOOK.with(|current| current.set(false));
    }
}

#[cfg(test)]
pub(crate) fn fail_restorable_workspaces_for_test() -> FailRestorableWorkspacesHookGuard {
    FAIL_RESTORABLE_WORKSPACES_HOOK.with(|current| current.set(true));
    FailRestorableWorkspacesHookGuard
}

#[cfg(test)]
pub(crate) fn set_requested_project_opens_hook(
    hook: impl Fn() -> futures::future::BoxFuture<'static, ()> + 'static,
) -> RequestedProjectOpensHookGuard {
    REQUESTED_PROJECT_OPENS_HOOK.with(|current| *current.borrow_mut() = Some(Rc::new(hook)));
    RequestedProjectOpensHookGuard
}

pub(crate) fn open_startup_request(
    request: OpenRequest,
    app_state: Arc<AppState>,
    restore_wait: impl Future<Output = ()> + 'static,
    cx: &mut App,
) -> Task<()> {
    let is_cli_connection = matches!(request.kind, Some(OpenRequestKind::CliConnection(_)));
    if !is_cli_connection && RequestedPaths::of_request(&request, cx).is_none() {
        handle_open_request(request, app_state, cx);
        return Task::ready(());
    }

    cx.spawn(async move |cx| {
        let restore_wait = restore_wait.fuse();
        futures::pin_mut!(restore_wait);
        let Some(mut request) =
            StartupRequest::read(request, &mut restore_wait, &app_state, cx).await
        else {
            return;
        };
        let Some(requested) = cx.update(|cx| request.requested_paths(cx)) else {
            request.open(app_state, None, cx);
            return;
        };
        let may_require_explicit_diff_target = requested.routes_diff_to_restored_workspace;

        let mut requested_future = cx
            .spawn({
                let fs = app_state.fs.clone();
                let db = cx.update(|cx| workspace::WorkspaceDb::global(cx));
                async move |_| RequestedProject::new(fs.as_ref(), &db, &requested).await
            })
            .fuse();
        let requested = futures::select_biased! {
            requested = requested_future => Some(requested),
            () = restore_wait => None,
        };
        let Some(requested) = requested else {
            if may_require_explicit_diff_target {
                request.fail(
                    "the restored startup workspace could not be established before the deadline"
                        .into(),
                );
                let app_state = Arc::clone(&app_state);
                let restore_continuation = cx.spawn(async move |mut cx| {
                    let requested = requested_future.await;
                    let mut restore_wait = futures::future::pending::<()>().fuse();
                    let (_, _, explicit_target, restore_continuation, _) =
                        restore_local_windows(&app_state, requested, &mut restore_wait, &mut cx)
                            .await;
                    if let Some(Err(error)) = explicit_target {
                        log::error!("Failed to load an exact saved workspace target: {error}");
                    }
                    if let Some(restore_continuation) = restore_continuation {
                        restore_continuation.await;
                    }
                });
                restore_continuation.await;
            } else {
                request.open(app_state, None, cx);
            }
            return;
        };
        let routes_diff_to_restored_workspace = requested.routes_diff_to_restored_workspace;
        let (
            restored_in_time,
            joins_restored_windows,
            explicit_target,
            restore_continuation,
            has_saved_placements,
        ) = restore_local_windows(&app_state, requested, &mut restore_wait, cx).await;
        let requires_explicit_diff_target =
            routes_diff_to_restored_workspace && has_saved_placements;
        let explicit_target = match explicit_target {
            Some(Ok(target)) => Some(target),
            Some(Err(error)) => {
                request.fail(error);
                if let Some(restore_continuation) = restore_continuation {
                    restore_continuation.await;
                }
                return;
            }
            None if requires_explicit_diff_target => {
                request
                    .fail("the exact restored startup workspace could not be established".into());
                if let Some(restore_continuation) = restore_continuation {
                    restore_continuation.await;
                }
                return;
            }
            None => None,
        };
        if !joins_restored_windows || !restored_in_time {
            request.open_in_new_window();
        }
        request.open(app_state, explicit_target, cx);
        if let Some(restore_continuation) = restore_continuation {
            restore_continuation.await;
        }
    })
}

enum StartupRequest {
    Cli {
        request: cli::CliRequest,
        requests: mpsc::UnboundedReceiver<cli::CliRequest>,
        responses: Box<dyn cli::CliResponseSink>,
    },
    Other(OpenRequest),
}

impl StartupRequest {
    async fn read(
        request: OpenRequest,
        mut restore_wait: &mut (impl FusedFuture<Output = ()> + Unpin),
        app_state: &Arc<AppState>,
        cx: &mut AsyncApp,
    ) -> Option<Self> {
        match request.kind {
            Some(OpenRequestKind::CliConnection((mut requests, responses))) => {
                let request = futures::select_biased! {
                    request = requests.next() => Some(request),
                    () = restore_wait => None,
                };
                let Some(request) = request else {
                    cx.spawn({
                        let app_state = app_state.clone();
                        async move |cx| {
                            handle_cli_connection((requests, responses), app_state, cx).await
                        }
                    })
                    .detach();
                    return None;
                };
                Some(Self::Cli {
                    request: request?,
                    requests,
                    responses,
                })
            }
            _ => Some(Self::Other(request)),
        }
    }

    fn requested_paths(&self, cx: &App) -> Option<RequestedPaths> {
        match self {
            Self::Cli { request, .. } => RequestedPaths::of_cli_request(request, cx),
            Self::Other(request) => RequestedPaths::of_request(request, cx),
        }
    }

    fn open_in_new_window(&mut self) {
        match self {
            Self::Cli {
                request: cli::CliRequest::Open { open_behavior, .. },
                ..
            } => *open_behavior = cli::OpenBehavior::AlwaysNew,
            Self::Cli { .. } => {}
            Self::Other(request) => request.open_behavior = Some(cli::OpenBehavior::AlwaysNew),
        }
    }

    fn fail(self, error: String) {
        match self {
            Self::Cli { responses, .. } => {
                responses
                    .send(cli::CliResponse::Stderr { message: error })
                    .log_err();
                responses
                    .send(cli::CliResponse::Exit { status: 1 })
                    .log_err();
            }
            Self::Other(_) => log::error!("Failed to route startup request: {error}"),
        }
    }

    fn open(
        self,
        app_state: Arc<AppState>,
        explicit_target: Option<workspace::WorkspaceOpenTarget>,
        cx: &mut AsyncApp,
    ) {
        match self {
            Self::Cli {
                request,
                requests,
                responses,
            } => cx
                .spawn(async move |cx| {
                    handle_cli_request_with_target(
                        request,
                        requests,
                        responses,
                        app_state,
                        explicit_target,
                        cx,
                    )
                    .await
                })
                .detach(),
            Self::Other(request) => cx.update(|cx| handle_open_request(request, app_state, cx)),
        }
    }
}

struct RequestedPaths {
    paths: Vec<String>,
    matching_paths: Vec<String>,
    is_explicit: bool,
    reuses_windows: bool,
    routes_diff_to_restored_workspace: bool,
    workspace_matching: workspace::WorkspaceMatching,
}

impl RequestedPaths {
    fn of_request(request: &OpenRequest, cx: &App) -> Option<Self> {
        let opens_local_paths = request.kind.is_none()
            && request.remote_connection.is_none()
            && request.open_channel_notes.is_empty()
            && request.join_channel.is_none()
            && (!request.open_paths.is_empty() || !request.diff_paths.is_empty());
        opens_local_paths.then(|| Self {
            paths: request.open_paths.clone(),
            matching_paths: request.open_paths.clone(),
            is_explicit: true,
            reuses_windows: !request.open_paths.is_empty()
                && request.diff_paths.is_empty()
                && !request.dev_container
                && matches!(
                    request.open_behavior,
                    None | Some(
                        cli::OpenBehavior::Default
                            | cli::OpenBehavior::ExistingWindow
                            | cli::OpenBehavior::Add
                    )
                ),
            routes_diff_to_restored_workspace: false,
            workspace_matching: crate::zed::open_options_for_request(
                request.open_behavior,
                &SerializedWorkspaceLocation::Local,
                cx,
            )
            .workspace_matching,
        })
    }

    fn of_cli_request(request: &cli::CliRequest, cx: &App) -> Option<Self> {
        let cli::CliRequest::Open {
            urls,
            paths,
            diff_paths,
            diff_all,
            wait,
            wsl,
            open_behavior,
            dev_container,
            env,
            cwd,
            ..
        } = request
        else {
            return None;
        };
        if *wait {
            return None;
        }
        if !urls.is_empty() {
            let request = OpenRequest::parse(
                RawOpenRequest {
                    urls: urls.clone(),
                    diff_paths: diff_paths.clone(),
                    diff_all: *diff_all,
                    dev_container: *dev_container,
                    wsl: wsl.clone(),
                    open_behavior: Some(*open_behavior),
                },
                cx,
            )
            .ok()?;
            return Self::of_request(&request, cx);
        }
        if paths.is_empty()
            && diff_paths.is_empty()
            && *open_behavior != cli::OpenBehavior::AlwaysNew
        {
            return None;
        }
        Some(Self {
            paths: paths.clone(),
            matching_paths: if paths.is_empty() && !diff_paths.is_empty() {
                cwd.as_ref()
                    .map(|cwd| cwd.to_string_lossy().into_owned())
                    .into_iter()
                    .collect()
            } else {
                paths.clone()
            },
            is_explicit: !paths.is_empty() || !diff_paths.is_empty(),
            reuses_windows: !paths.is_empty()
                && diff_paths.is_empty()
                && !dev_container
                && env.is_none()
                && matches!(
                    open_behavior,
                    cli::OpenBehavior::Default
                        | cli::OpenBehavior::ExistingWindow
                        | cli::OpenBehavior::Add
                ),
            routes_diff_to_restored_workspace: routes_diff_to_restored_workspace(request),
            workspace_matching: crate::zed::open_options_for_behavior(
                *open_behavior,
                &SerializedWorkspaceLocation::Local,
                cx,
            )
            .workspace_matching,
        })
    }
}

fn routes_diff_to_restored_workspace(request: &cli::CliRequest) -> bool {
    let cli::CliRequest::Open {
        urls,
        paths,
        diff_paths,
        wait,
        open_behavior,
        env,
        dev_container,
        cwd,
        ..
    } = request
    else {
        return false;
    };

    urls.is_empty()
        && paths.is_empty()
        && !diff_paths.is_empty()
        && !wait
        && *open_behavior == cli::OpenBehavior::AlwaysNew
        && env.is_none()
        && !dev_container
        && cwd.is_some()
}

#[derive(Clone)]
struct RequestedProject {
    is_explicit: bool,
    can_match_saved_workspace: bool,
    routes_diff_to_restored_workspace: bool,
    diff_route_roots: Option<PathList>,
    should_fallback_to_existing_workspace: bool,
    has_saved_workspace_for_requested_paths: bool,
    paths: Vec<PathBuf>,
    matching_paths: Vec<(PathBuf, bool)>,
    roots: Vec<PathBuf>,
    repositories: PathList,
    workspace_matching: workspace::WorkspaceMatching,
    joins_restored_windows: bool,
}

impl RequestedProject {
    async fn new(fs: &dyn Fs, db: &workspace::WorkspaceDb, requested: &RequestedPaths) -> Self {
        #[cfg(test)]
        if let Some(hook) = REQUESTED_PROJECT_NEW_HOOK.with(|hook| hook.borrow().clone()) {
            hook().await;
        }
        let matching_paths = derive_paths_with_position(fs, &requested.matching_paths)
            .await
            .into_iter()
            .map(|path| path.path)
            .collect::<Vec<_>>();
        let mut matching_path_directories = Vec::with_capacity(matching_paths.len());
        for path in &matching_paths {
            matching_path_directories.push(fs.is_dir(path).await);
        }
        let matching_paths = resolved_paths(fs, &matching_paths).await;
        let matching_paths: Vec<(PathBuf, bool)> = matching_paths
            .into_iter()
            .zip(matching_path_directories)
            .collect();
        let paths = derive_paths_with_position(fs, &requested.paths)
            .await
            .into_iter()
            .map(|path| path.path)
            .collect::<Vec<_>>();
        let mut workspace_paths = paths.clone();
        if workspace_paths.is_empty() {
            workspace_paths = matching_paths
                .iter()
                .map(|(path, _)| path.clone())
                .collect();
        }
        let mut path_directories = Vec::with_capacity(paths.len());
        for path in &paths {
            path_directories.push(fs.is_dir(path).await);
        }
        let has_saved_workspace_for_paths = db.has_workspace_for_roots(&paths);
        let joins_restored_windows = requested.reuses_windows
            && !has_saved_workspace_for_paths
            && !path_directories.iter().any(|is_directory| *is_directory);
        let paths = resolved_paths(fs, &workspace_paths).await;
        let has_saved_workspace_for_requested_paths = db.has_workspace_for_roots(&paths);
        let should_fallback_to_existing_workspace = requested.reuses_windows
            && !paths.is_empty()
            && !has_saved_workspace_for_requested_paths
            && workspace::should_fallback_to_existing_workspace(
                fs,
                &paths,
                &workspace::OpenOptions {
                    workspace_matching: requested.workspace_matching.clone(),
                    ..Default::default()
                },
            )
            .await;
        let roots = outermost_paths(&paths);
        let repositories = PathList::new(&repository_paths(fs, &roots).await);
        Self {
            is_explicit: requested.is_explicit,
            can_match_saved_workspace: requested.reuses_windows
                || requested.routes_diff_to_restored_workspace,
            routes_diff_to_restored_workspace: requested.routes_diff_to_restored_workspace,
            diff_route_roots: requested
                .routes_diff_to_restored_workspace
                .then(|| PathList::new(&roots)),
            should_fallback_to_existing_workspace,
            has_saved_workspace_for_requested_paths,
            paths,
            matching_paths,
            roots,
            repositories,
            workspace_matching: requested.workspace_matching.clone(),
            joins_restored_windows,
        }
    }

    async fn opens(&self, fs: &dyn Fs, roots: &[PathBuf]) -> bool {
        if roots.is_empty() {
            return false;
        }
        #[cfg(test)]
        if let Some(hook) = REQUESTED_PROJECT_OPENS_HOOK.with(|hook| hook.borrow().clone()) {
            hook().await;
        }
        let roots = resolved_paths(fs, roots).await;
        let outermost_roots = outermost_paths(&roots);
        if outermost_roots.iter().all(|root| self.paths.contains(root))
            && self.roots.iter().all(|path| outermost_roots.contains(path))
        {
            return true;
        }
        PathList::new(&repository_paths(fs, &roots).await) == self.repositories
    }

    async fn matches_restored_window(
        &self,
        multi_workspace: &workspace::SerializedMultiWorkspace,
        app_state: &AppState,
        cx: &mut AsyncApp,
    ) -> anyhow::Result<bool> {
        let saved = &multi_workspace.active_workspace;
        if saved.location != SerializedWorkspaceLocation::Local {
            return Ok(false);
        }
        if self.should_fallback_to_existing_workspace {
            return Ok(true);
        }
        if self.routes_diff_to_restored_workspace {
            let roots = resolved_paths(app_state.fs.as_ref(), saved.paths.paths()).await;
            return Ok(self.diff_route_roots.as_ref() == Some(&PathList::new(&roots)));
        }
        if self.workspace_matching == workspace::WorkspaceMatching::None {
            return Ok(false);
        }
        if self.has_saved_workspace_for_requested_paths
            && PathList::new(saved.paths.paths()) != PathList::new(&self.paths)
        {
            return Ok(false);
        }

        let mut roots = saved.paths.paths().to_vec();
        for group in &multi_workspace.state.project_groups {
            let key = ProjectGroupKey::from(group.clone());
            if key.host().is_none() {
                roots.extend(key.path_list().paths().iter().cloned());
            }
        }
        if roots.is_empty() {
            return Ok(false);
        }

        let matching_paths = self
            .matching_paths
            .iter()
            .map(|(path, _is_directory)| path.as_path())
            .collect::<Vec<_>>();
        let matching = match self.workspace_matching {
            workspace::WorkspaceMatching::None => return Ok(false),
            workspace::WorkspaceMatching::MatchExact => project::PathVisibilityMatching::MatchExact,
            workspace::WorkspaceMatching::MatchSubpaths => {
                project::PathVisibilityMatching::MatchSubpaths
            }
            workspace::WorkspaceMatching::MatchSubdirectory => {
                project::PathVisibilityMatching::MatchSubdirectory
            }
        };
        Ok(project::Project::visibility_for_paths_without_project(
            &roots,
            &matching_paths
                .iter()
                .map(|path| path.to_path_buf())
                .collect::<Vec<_>>(),
            matching,
            app_state.fs.clone(),
            cx,
        )
        .await?
        .is_some())
    }

    async fn window_to_restore(
        &self,
        fs: &dyn Fs,
        mut multi_workspace: workspace::SerializedMultiWorkspace,
    ) -> Option<workspace::SerializedMultiWorkspace> {
        let saved = &multi_workspace.active_workspace;
        if saved.location != SerializedWorkspaceLocation::Local {
            return None;
        }
        if self.routes_diff_to_restored_workspace {
            return Some(multi_workspace);
        }
        let opens_saved_workspace = self.opens(fs, saved.paths.paths()).await;
        if opens_saved_workspace {
            return None;
        }
        let mut project_groups = Vec::new();
        for group in std::mem::take(&mut multi_workspace.state.project_groups) {
            let key = ProjectGroupKey::from(group.clone());
            if key.host().is_some() || !self.opens(fs, key.path_list().paths()).await {
                project_groups.push(group);
            }
        }
        multi_workspace.state.project_groups = project_groups;
        Some(multi_workspace)
    }
}

async fn restore_local_windows(
    app_state: &Arc<AppState>,
    requested: RequestedProject,
    mut restore_wait: &mut (impl FusedFuture<Output = ()> + Unpin),
    cx: &mut AsyncApp,
) -> (
    bool,
    bool,
    Option<Result<workspace::WorkspaceOpenTarget, String>>,
    Option<Task<()>>,
    bool,
) {
    let restore_on_startup = cx.update(|cx| WorkspaceSettings::get_global(cx).restore_on_startup);
    let skip_unmatched_last_workspace = matches!(
        restore_on_startup,
        workspace::RestoreOnStartupBehavior::LastWorkspace
    );
    let can_join_restored_window = requested.joins_restored_windows
        || (requested.can_match_saved_workspace
            && !requested.routes_diff_to_restored_workspace
            && !requested.matching_paths.is_empty()
            && requested.paths.is_empty()
            && requested.is_explicit);
    let has_last_workspace_request = skip_unmatched_last_workspace && requested.is_explicit;
    let fs = app_state.fs.clone();
    let mut windows_to_restore = cx
        .spawn({
            let app_state = app_state.clone();
            let fs = fs.clone();
            let requested = requested.clone();
            async move |cx| -> anyhow::Result<
                Option<(bool, Vec<workspace::SerializedMultiWorkspace>)>,
            > {
                let Some(mut multi_workspaces) = restorable_workspaces(cx, &app_state).await?
                else {
                    return Ok(None);
                };
                let has_saved_placements = !multi_workspaces.is_empty();
                if requested.joins_restored_windows {
                    multi_workspaces.sort_by_key(|multi_workspace| {
                        let roots = multi_workspace.active_workspace.paths.paths();
                        requested
                            .paths
                            .iter()
                            .any(|path| roots.iter().any(|root| path.starts_with(root)))
                    });
                }
                let mut windows_to_restore = Vec::new();
                if has_last_workspace_request && !requested.can_match_saved_workspace {
                    return Ok(Some((has_saved_placements, windows_to_restore)));
                }
                for multi_workspace in multi_workspaces {
                    if has_last_workspace_request {
                        if has_local_active_workspace(&multi_workspace) {
                            if requested
                                .matches_restored_window(&multi_workspace, &app_state, cx)
                                .await
                                .log_err()
                                .unwrap_or(false)
                            {
                                windows_to_restore.push(multi_workspace);
                            }
                        }
                        continue;
                    }
                    windows_to_restore.extend(
                        requested
                            .window_to_restore(fs.as_ref(), multi_workspace)
                            .await,
                    );
                }
                Ok(Some((has_saved_placements, windows_to_restore)))
            }
        })
        .fuse();
    let (has_saved_placements, windows_to_restore) = futures::select_biased! {
        windows_to_restore = windows_to_restore => match windows_to_restore {
            Ok(Some(windows_to_restore)) => windows_to_restore,
            Ok(None) => (false, Vec::new()),
            Err(error) => {
                return (
                    false,
                    can_join_restored_window,
                    Some(Err(format!("failed to load saved workspaces: {error:#}"))),
                    None,
                    true,
                );
            }
        },
        () = restore_wait => {
            if requested.routes_diff_to_restored_workspace && !has_last_workspace_request {
                let app_state = Arc::clone(app_state);
                let fs = fs.clone();
                let continuation = cx.spawn(async move |mut cx| {
                    match windows_to_restore.await {
                        Ok(Some((_, remaining))) => {
                            restore_local_workspaces_in_order(
                                remaining,
                                app_state,
                                fs,
                                true,
                                &mut cx,
                            )
                            .await;
                        }
                        Ok(None) => {}
                        Err(error) => log::error!("Failed to load saved workspaces: {error:#}"),
                    }
                });
                return (
                    false,
                    can_join_restored_window,
                    Some(Err(
                        "the restored startup workspace could not be established before the deadline".into(),
                    )),
                    Some(continuation),
                    true,
                );
            }
            return (false, can_join_restored_window, None, None, true);
        }
    };

    let mut explicit_target = None;
    let diff_route_candidate = if requested.routes_diff_to_restored_workspace {
        let saved_workspaces = windows_to_restore
            .iter()
            .map(|multi_workspace| multi_workspace.active_workspace.clone())
            .collect::<Vec<_>>();
        let diff_route_roots = requested.diff_route_roots.clone();
        let fs_for_candidates = fs.clone();
        let find_candidates = async move {
            let mut candidates = Vec::new();
            for saved in saved_workspaces {
                if saved.location == SerializedWorkspaceLocation::Local
                    && diff_route_roots.as_ref()
                        == Some(&PathList::new(
                            &resolved_paths(fs_for_candidates.as_ref(), saved.paths.paths()).await,
                        ))
                {
                    candidates.push(saved);
                }
            }
            candidates
        }
        .fuse();
        futures::pin_mut!(find_candidates);
        let candidates = futures::select_biased! {
            candidates = find_candidates => Some(candidates),
            () = restore_wait => None,
        };
        let Some(mut candidates) = candidates else {
            let continuation = if has_last_workspace_request {
                None
            } else {
                Some(continue_restoring_local_workspaces(
                    windows_to_restore,
                    Arc::clone(app_state),
                    fs.clone(),
                    true,
                    cx,
                ))
            };
            return (
                false,
                can_join_restored_window,
                Some(Err(
                    "the restored startup workspace could not be established before the deadline"
                        .into(),
                )),
                continuation,
                has_saved_placements,
            );
        };
        if candidates.len() > 1 {
            explicit_target = Some(Err(
                "multiple restored workspaces match the startup diff request".into(),
            ));
            None
        } else {
            candidates.pop()
        }
    } else {
        None
    };

    let mut error_count = 0;
    let mut restored_in_time = true;
    let mut matching_saved_workspace = false;
    let mut restore_continuation = None;
    let mut windows_to_restore = windows_to_restore.into_iter();
    while let Some(multi_workspace) = windows_to_restore.next() {
        let is_diff_route_candidate = diff_route_candidate.as_ref().is_some_and(|candidate| {
            candidate.workspace_id == multi_workspace.active_workspace.workspace_id
                && candidate.window_id == multi_workspace.active_workspace.window_id
        });
        let saved = multi_workspace.active_workspace;
        let (restoring, restored_project) = begin_local_workspace_restore(
            workspace::SerializedMultiWorkspace {
                active_workspace: saved.clone(),
                state: multi_workspace.state,
            },
            app_state.clone(),
            fs.clone(),
            !(has_last_workspace_request && requested.should_fallback_to_existing_workspace),
            cx,
        );
        let mut restoring = restoring.fuse();
        let restored = futures::select_biased! {
            restored = restoring => Some(restored),
            () = restore_wait => None,
        };
        match restored {
            Some(Ok(window)) => {
                let matches_requested_paths = has_last_workspace_request
                    && requested.can_match_saved_workspace
                    && (is_diff_route_candidate
                        || requested.should_fallback_to_existing_workspace
                        || cx.update(|cx| {
                            window.read(cx).is_ok_and(|multi_workspace| {
                                let matching_paths = requested
                                    .matching_paths
                                    .iter()
                                    .map(|(path, _is_directory)| path.as_path())
                                    .collect::<Vec<_>>();
                                multi_workspace.workspaces().any(|workspace| {
                                    workspace::workspace_path_visibility(
                                        workspace.read(cx).project().read(cx),
                                        &matching_paths,
                                        &requested.workspace_matching,
                                        cx,
                                    )
                                    .is_some()
                                })
                            })
                        }));
                if has_last_workspace_request && !matches_requested_paths {
                    window
                        .update(cx, |_, window, _| window.remove_window())
                        .log_err();
                    continue;
                }
                if is_diff_route_candidate {
                    let matches = cx.update(|cx| {
                        window.read(cx).ok().and_then(|multi_workspace| {
                            let workspaces = multi_workspace
                                .workspaces()
                                .filter(|workspace| {
                                    workspace.read(cx).database_id() == Some(saved.workspace_id)
                                })
                                .cloned()
                                .collect::<Vec<_>>();
                            (workspaces.len() == 1)
                                .then(|| workspaces.into_iter().next())
                                .flatten()
                        })
                    });
                    explicit_target = Some(match matches {
                        Some(workspace) => Ok(workspace::WorkspaceOpenTarget {
                            window,
                            workspace,
                            visible: workspace::OpenVisible::All,
                        }),
                        None => Err(
                            "the restored startup workspace placement is ambiguous or unavailable"
                                .into(),
                        ),
                    });
                }
                matching_saved_workspace |= matches_requested_paths || is_diff_route_candidate;
                window
                    .update(cx, |_, window, _| window.activate_window())
                    .log_err();
            }
            Some(Err(error)) => {
                log::error!("Failed to restore workspace: {error:#}");
                error_count += 1;
                if is_diff_route_candidate {
                    explicit_target = Some(Err(
                        "the restored startup workspace could not be restored".into(),
                    ));
                    if !has_last_workspace_request {
                        let remaining = windows_to_restore.collect::<Vec<_>>();
                        restore_continuation = Some(continue_restoring_local_workspaces(
                            remaining,
                            app_state.clone(),
                            fs.clone(),
                            !(has_last_workspace_request
                                && requested.should_fallback_to_existing_workspace),
                            cx,
                        ));
                    }
                    break;
                }
            }
            None => {
                let window = restored_project
                    .get()
                    .and_then(|project| cx.update(|cx| window_of_project(project, cx)));
                if has_last_workspace_request {
                    if let Some(window) = window {
                        window
                            .update(cx, |_, window, _| window.remove_window())
                            .log_err();
                    }
                    drop(restoring);
                } else {
                    let has_window = window.is_some();
                    if let Some(window) = window {
                        window
                            .update(cx, |_, window, _| window.activate_window())
                            .log_err();
                    }
                    if requested.routes_diff_to_restored_workspace {
                        if explicit_target.is_none() {
                            explicit_target = Some(Err(
                                "the restored startup workspace could not be established before the deadline"
                                    .into(),
                            ));
                        }
                        let remaining = windows_to_restore.collect::<Vec<_>>();
                        let app_state = Arc::clone(app_state);
                        restore_continuation = Some(cx.spawn(async move |mut cx| {
                            if let Some(window) = restoring.await.log_err() {
                                window
                                    .update(cx, |_, window, _| window.activate_window())
                                    .log_err();
                            }
                            restore_local_workspaces_in_order(
                                remaining,
                                app_state.clone(),
                                fs.clone(),
                                !(has_last_workspace_request
                                    && requested.should_fallback_to_existing_workspace),
                                &mut cx,
                            )
                            .await;
                        }));
                    } else if has_window {
                        cx.spawn(async move |_| {
                            restoring.await.log_err();
                        })
                        .detach();
                    }
                }
                restored_in_time = false;
                if is_diff_route_candidate {
                    if explicit_target.is_none() {
                        explicit_target = Some(Err(
                            "the restored startup workspace did not finish restoring before the deadline".into(),
                        ));
                    }
                    break;
                }
                if requested.routes_diff_to_restored_workspace {
                    break;
                }
                break;
            }
        }
    }
    if error_count > 0 {
        let message = restore_errors_message(error_count);
        cx.update(|cx| show_toast_in_active_workspace(&message, cx));
    }
    (
        restored_in_time,
        if has_last_workspace_request {
            matching_saved_workspace
        } else {
            can_join_restored_window || matching_saved_workspace
        },
        explicit_target,
        restore_continuation,
        has_saved_placements,
    )
}

fn begin_local_workspace_restore(
    multi_workspace: workspace::SerializedMultiWorkspace,
    app_state: Arc<AppState>,
    fs: Arc<dyn Fs>,
    wait_for_initial_scan: bool,
    cx: &mut AsyncApp,
) -> (
    LocalBoxFuture<'static, anyhow::Result<WindowHandle<MultiWorkspace>>>,
    Rc<Cell<Option<EntityId>>>,
) {
    #[cfg(test)]
    if FAIL_WORKSPACE_RESTORE_HOOK
        .with(|current| current.get() == Some(multi_workspace.active_workspace.workspace_id))
    {
        return (
            futures::future::ready(Err(anyhow::anyhow!(
                "workspace restoration failed by test hook"
            )))
            .boxed_local(),
            Rc::new(Cell::new(None)),
        );
    }

    let restored_project = Rc::new(Cell::new(None));
    let project_created = cx.update(|cx| {
        cx.observe_new::<Project>({
            let restored_project = restored_project.clone();
            move |_, _, cx| {
                if restored_project.get().is_none() {
                    restored_project.set(Some(cx.entity_id()));
                }
            }
        })
    });
    let restoring = cx.update(|cx| {
        workspace::open_saved_workspace(&multi_workspace.active_workspace, app_state, true, cx)
    });
    drop(project_created);

    let restoring = restoring
        .then({
            let mut cx = cx.clone();
            let workspace_id = multi_workspace.active_workspace.workspace_id;
            let state = multi_workspace.state;
            async move |window| {
                let window = window?;
                workspace::restore_native_window_state(window, workspace_id, &mut cx);
                workspace::apply_restored_multiworkspace_state(window, &state, fs, &mut cx).await;
                let projects = cx.update(|cx| {
                    window.read_with(cx, |multi_workspace, cx| {
                        multi_workspace
                            .workspaces()
                            .map(|workspace| workspace.read(cx).project().clone())
                            .collect::<Vec<_>>()
                    })
                })?;
                if wait_for_initial_scan {
                    for project in projects {
                        let initial_scan = cx.update(|cx| {
                            project.read_with(cx, |project, cx| project.wait_for_initial_scan(cx))
                        });
                        initial_scan.await;
                    }
                }
                anyhow::Ok(window)
            }
        })
        .boxed_local();
    (restoring, restored_project)
}

fn continue_restoring_local_workspaces(
    remaining: Vec<workspace::SerializedMultiWorkspace>,
    app_state: Arc<AppState>,
    fs: Arc<dyn Fs>,
    wait_for_initial_scan: bool,
    cx: &mut AsyncApp,
) -> Task<()> {
    cx.spawn(async move |mut cx| {
        restore_local_workspaces_in_order(remaining, app_state, fs, wait_for_initial_scan, &mut cx)
            .await;
    })
}

async fn restore_local_workspaces_in_order(
    remaining: Vec<workspace::SerializedMultiWorkspace>,
    app_state: Arc<AppState>,
    fs: Arc<dyn Fs>,
    wait_for_initial_scan: bool,
    cx: &mut AsyncApp,
) {
    for multi_workspace in remaining {
        let (restoring, _) = begin_local_workspace_restore(
            multi_workspace,
            app_state.clone(),
            fs.clone(),
            wait_for_initial_scan,
            cx,
        );
        if let Some(window) = restoring.await.log_err() {
            window
                .update(cx, |_, window, _| window.activate_window())
                .log_err();
        }
    }
}

fn has_local_active_workspace(multi_workspace: &workspace::SerializedMultiWorkspace) -> bool {
    multi_workspace.active_workspace.location == SerializedWorkspaceLocation::Local
}

fn window_of_project(project: EntityId, cx: &App) -> Option<WindowHandle<MultiWorkspace>> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .find(|window| {
            window.read(cx).is_ok_and(|multi_workspace| {
                multi_workspace
                    .workspaces()
                    .any(|workspace| workspace.read(cx).project().entity_id() == project)
            })
        })
}

async fn resolved_paths(fs: &dyn Fs, paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut resolved = Vec::with_capacity(paths.len());
    for path in paths {
        let path = fs.canonicalize(path).await.unwrap_or_else(|_| path.clone());
        resolved.push(
            SanitizedPath::from_arc(Arc::from(path.as_path()))
                .as_path()
                .to_path_buf(),
        );
    }
    resolved
}

fn outermost_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths
        .iter()
        .filter(|path| {
            !paths
                .iter()
                .any(|other| other != *path && path.starts_with(other))
        })
        .cloned()
        .collect()
}

async fn repository_paths(fs: &dyn Fs, paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut repositories = Vec::with_capacity(paths.len());
    for path in paths {
        repositories.push(
            match project::discover_root_repo_common_dir(path, fs).await {
                Some(common_dir) if !project::is_submodule_git_dir(&common_dir) => {
                    project::repo_identity_path(&common_dir, PathStyle::local()).to_path_buf()
                }
                _ => path.clone(),
            },
        );
    }
    repositories
}

fn restore_errors_message(error_count: usize) -> String {
    if error_count == 1 {
        "Failed to restore 1 workspace. Check logs for details.".to_string()
    } else {
        format!(
            "Failed to restore {} workspaces. Check logs for details.",
            error_count
        )
    }
}

fn show_toast_in_active_workspace(message: &str, cx: &mut App) -> bool {
    if let Some(window) = cx.active_window()
        && let Some(multi_workspace) = window.downcast::<MultiWorkspace>()
    {
        multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.show_toast(
                        Toast::new(NotificationId::unique::<()>(), message.to_string()),
                        cx,
                    )
                });
            })
            .ok();
        return true;
    }
    false
}

fn handle_open_request(request: OpenRequest, app_state: Arc<AppState>, cx: &mut App) {
    if let Some(kind) = request.kind {
        match kind {
            OpenRequestKind::CliConnection(connection) => {
                cx.spawn(async move |cx| handle_cli_connection(connection, app_state, cx).await)
                    .detach();
            }
            OpenRequestKind::FocusApp => {
                cx.spawn(async move |cx| {
                    if workspace::activate_any_workspace_window(cx).is_some() {
                        return anyhow::Ok(());
                    }
                    restore_or_create_workspace(app_state, cx).await
                })
                .detach_and_log_err(cx);
            }
            OpenRequestKind::Extension { extension_id } => {
                cx.spawn(async move |cx| {
                    let workspace =
                        workspace::get_any_active_multi_workspace(app_state, cx.clone()).await?;
                    workspace.update(cx, |_, window, cx| {
                        window.dispatch_action(
                            Box::new(zed_actions::Extensions {
                                category_filter: None,
                                id: Some(extension_id),
                            }),
                            cx,
                        );
                    })
                })
                .detach_and_log_err(cx);
            }
            OpenRequestKind::AgentPanel {
                external_source_prompt,
            } => {
                cx.spawn(async move |cx| {
                    let multi_workspace =
                        workspace::get_any_active_multi_workspace(app_state, cx.clone()).await?;

                    let panels_task = multi_workspace.update(cx, |multi_workspace, _, cx| {
                        multi_workspace
                            .workspace()
                            .update(cx, |workspace, _| workspace.take_panels_task())
                    })?;
                    if let Some(task) = panels_task {
                        task.await.log_err();
                    }

                    multi_workspace.update(cx, |multi_workspace, window, cx| {
                        multi_workspace.workspace().update(cx, |workspace, cx| {
                            if let Some(panel) = workspace.focus_panel::<AgentPanel>(window, cx) {
                                panel.update(cx, |panel, cx| {
                                    panel.new_agent_thread_with_external_source_prompt(
                                        external_source_prompt,
                                        window,
                                        cx,
                                    );
                                });
                            } else {
                                log::warn!(
                                    "zed://agent received but the AgentPanel is not registered \
                                     (is `disable_ai` enabled?)"
                                );
                            }
                        });
                    })
                })
                .detach_and_log_err(cx);
            }
            OpenRequestKind::InstallSkill { content } => {
                cx.spawn(async move |cx| {
                    let multi_workspace =
                        workspace::get_any_active_multi_workspace(app_state, cx.clone()).await?;

                    multi_workspace.update(cx, |_multi_workspace, _window, cx| {
                        settings_ui::open_skill_creator(
                            settings_ui::pages::SkillCreatorOpenMode::Install { content },
                            Some(multi_workspace),
                            cx,
                        );
                    })
                })
                .detach_and_log_err(cx);
            }
            OpenRequestKind::DockMenuAction { index } => {
                cx.perform_dock_menu_action(index);
            }
            OpenRequestKind::BuiltinJsonSchema { schema_path } => {
                workspace::with_active_or_new_workspace(cx, |_workspace, window, cx| {
                    cx.spawn_in(window, async move |workspace, cx| {
                        let res = async move {
                            let json = app_state.languages.language_for_name("JSONC").await.ok();
                            let lsp_store = workspace.update(cx, |workspace, cx| {
                                workspace
                                    .project()
                                    .update(cx, |project, _| project.lsp_store())
                            })?;
                            let uri = format!("zed://schemas/{}", schema_path);
                            let json_schema_content =
                                json_schema_store::handle_schema_request(lsp_store, uri, cx)
                                    .await?;
                            let json_schema_value: serde_json::Value =
                                serde_json::from_str(&json_schema_content)
                                    .context("Failed to parse JSON Schema")?;
                            let json_schema_content =
                                serde_json::to_string_pretty(&json_schema_value)
                                    .context("Failed to serialize JSON Schema as JSON")?;
                            let buffer_task = workspace.update(cx, |workspace, cx| {
                                workspace.project().update(cx, |project, cx| {
                                    project.create_buffer(json, false, cx)
                                })
                            })?;

                            let buffer = buffer_task.await?;

                            workspace.update_in(cx, |workspace, window, cx| {
                                buffer.update(cx, |buffer, cx| {
                                    buffer.edit([(0..0, json_schema_content)], None, cx);
                                    buffer.edit(
                                        [(0..0, format!("// {} JSON Schema\n", schema_path))],
                                        None,
                                        cx,
                                    );
                                });

                                workspace.add_item_to_active_pane(
                                    Box::new(cx.new(|cx| {
                                        let mut editor =
                                            editor::Editor::for_buffer(buffer, None, window, cx);
                                        editor.set_read_only(true);
                                        editor
                                    })),
                                    None,
                                    true,
                                    window,
                                    cx,
                                );
                            })
                        }
                        .await;
                        res.context("Failed to open builtin JSON Schema").log_err();
                    })
                    .detach();
                });
            }
            OpenRequestKind::Setting { setting_path } => {
                // zed://settings/languages/$(language)/tab_size  - DONT SUPPORT
                // zed://settings/languages/Rust/tab_size  - SUPPORT
                // languages.$(language).tab_size
                // [ languages $(language) tab_size]
                cx.spawn(async move |cx| {
                    let workspace =
                        workspace::get_any_active_multi_workspace(app_state, cx.clone()).await?;

                    workspace.update(cx, |_, window, cx| match setting_path {
                        None => window.dispatch_action(Box::new(zed_actions::OpenSettings), cx),
                        Some(setting_path) => window.dispatch_action(
                            Box::new(zed_actions::OpenSettingsAt {
                                path: setting_path,
                                target: None,
                            }),
                            cx,
                        ),
                    })
                })
                .detach_and_log_err(cx);
            }
            OpenRequestKind::GitClone { repo_url } => {
                workspace::with_active_or_new_workspace(cx, |_workspace, window, cx| {
                    if window.is_window_active() {
                        clone_and_open(
                            repo_url,
                            cx.weak_entity(),
                            window,
                            cx,
                            Arc::new(|workspace: &mut workspace::Workspace, window, cx| {
                                workspace.focus_panel::<ProjectPanel>(window, cx);
                            }),
                        );
                        return;
                    }

                    let subscription = Rc::new(RefCell::new(None));
                    subscription.replace(Some(cx.observe_in(&cx.entity(), window, {
                        let subscription = subscription.clone();
                        let repo_url = repo_url;
                        move |_, workspace_entity, window, cx| {
                            if window.is_window_active() && subscription.take().is_some() {
                                clone_and_open(
                                    repo_url.clone(),
                                    workspace_entity.downgrade(),
                                    window,
                                    cx,
                                    Arc::new(|workspace: &mut workspace::Workspace, window, cx| {
                                        workspace.focus_panel::<ProjectPanel>(window, cx);
                                    }),
                                );
                            }
                        }
                    })));
                });
            }
            OpenRequestKind::GitCommit { sha } => {
                let base_open_options = zed::open_options_for_request(
                    request.open_behavior,
                    &workspace::SerializedWorkspaceLocation::Local,
                    cx,
                );
                cx.spawn(async move |cx| {
                    let paths_with_position =
                        derive_paths_with_position(app_state.fs.as_ref(), request.open_paths).await;
                    let (workspace, _results) = open_paths_with_positions(
                        &paths_with_position,
                        &[],
                        false,
                        app_state,
                        base_open_options,
                        cx,
                    )
                    .await?;

                    workspace
                        .update(cx, |multi_workspace, window, cx| {
                            multi_workspace
                                .workspace()
                                .clone()
                                .update(cx, |workspace, cx| {
                                    let Some(repo) =
                                        workspace.project().read(cx).active_repository(cx)
                                    else {
                                        log::error!("no active repository found for commit view");
                                        return Err(anyhow::anyhow!("no active repository found"));
                                    };

                                    git_ui::commit_view::CommitView::open(
                                        sha,
                                        repo.downgrade(),
                                        workspace.weak_handle(),
                                        Default::default(),
                                        window,
                                        cx,
                                    );
                                    Ok(())
                                })
                        })
                        .log_err();

                    anyhow::Ok(())
                })
                .detach_and_log_err(cx);
            }
        }

        return;
    }

    if let Some(connection_options) = request.remote_connection {
        let open_behavior = request.open_behavior;
        let location = workspace::SerializedWorkspaceLocation::Remote(connection_options.clone());
        let base_open_options = zed::open_options_for_request(open_behavior, &location, cx);
        cx.spawn(async move |cx| {
            let paths: Vec<PathBuf> = request.open_paths.into_iter().map(PathBuf::from).collect();
            open_remote_project(connection_options, paths, app_state, base_open_options, cx).await
        })
        .detach_and_log_err(cx);
        return;
    }

    let mut task = None;
    let dev_container = request.dev_container;
    if !request.open_paths.is_empty() || !request.diff_paths.is_empty() {
        let app_state = app_state.clone();
        let base_open_options = zed::open_options_for_request(
            request.open_behavior,
            &workspace::SerializedWorkspaceLocation::Local,
            cx,
        );
        task = Some(cx.spawn(async move |cx| {
            let paths_with_position =
                derive_paths_with_position(app_state.fs.as_ref(), request.open_paths).await;
            let (_window, results) = open_paths_with_positions(
                &paths_with_position,
                &request.diff_paths,
                request.diff_all,
                app_state,
                workspace::OpenOptions {
                    open_in_dev_container: dev_container,
                    ..base_open_options
                },
                cx,
            )
            .await?;
            for result in results.into_iter().flatten() {
                if let Err(err) = result {
                    log::error!("Error opening path: {err:#}");
                }
            }
            anyhow::Ok(())
        }));
    }

    if !request.open_channel_notes.is_empty() || request.join_channel.is_some() {
        cx.spawn(async move |cx| {
            let result = maybe!(async {
                if let Some(task) = task {
                    task.await?;
                }
                let client = app_state.client.clone();
                // we continue even if connection fails as join_channel/ open channel notes will
                // show a visible error message.
                client.connect(true, cx).await.into_response().log_err();

                if let Some(channel_id) = request.join_channel {
                    cx.update(|cx| {
                        workspace::join_channel(
                            client::ChannelId(channel_id),
                            app_state.clone(),
                            None,
                            None,
                            cx,
                        )
                    })
                    .await?;
                }

                let workspace_window =
                    workspace::get_any_active_multi_workspace(app_state, cx.clone()).await?;

                let workspace = workspace_window.read_with(cx, |mw, _| mw.workspace().clone())?;
                let weak_workspace = workspace.downgrade();

                let mut promises = Vec::new();
                for (channel_id, heading) in request.open_channel_notes {
                    promises.push(cx.update_window(workspace_window.into(), |_, window, cx| {
                        ChannelView::open(
                            client::ChannelId(channel_id),
                            heading,
                            workspace.clone(),
                            window,
                            cx,
                        )
                    })?)
                }
                for result in future::join_all(promises).await {
                    result.notify_workspace_async_err(weak_workspace.clone(), cx);
                }
                anyhow::Ok(())
            })
            .await;
            if let Err(err) = result {
                fail_to_open_window_async(err, cx);
            }
        })
        .detach()
    } else if let Some(task) = task {
        cx.spawn(async move |cx| {
            if let Err(err) = task.await {
                fail_to_open_window_async(err, cx);
            }
        })
        .detach();
    }
}

async fn authenticate(client: Arc<Client>, cx: &AsyncApp) -> Result<()> {
    if stdout_is_a_pty() {
        if client::IMPERSONATE_LOGIN.is_some() {
            client.sign_in_with_optional_connect(false, cx).await?;
        } else if client.has_credentials(cx).await {
            client.sign_in_with_optional_connect(true, cx).await?;
        }
    } else if client.has_credentials(cx).await {
        client.sign_in_with_optional_connect(true, cx).await?;
    }

    Ok(())
}

async fn system_id() -> Result<IdType> {
    let key_name = "system_id".to_string();
    let db = GlobalKeyValueStore::global();

    if let Ok(Some(system_id)) = db.read_kvp(&key_name) {
        return Ok(IdType::Existing(system_id));
    }

    let system_id = Uuid::new_v4().to_string();

    db.write_kvp(key_name, system_id.clone()).await?;

    Ok(IdType::New(system_id))
}

async fn installation_id(db: KeyValueStore) -> Result<IdType> {
    let legacy_key_name = "device_id".to_string();
    let key_name = "installation_id".to_string();

    // Migrate legacy key to new key
    if let Ok(Some(installation_id)) = db.read_kvp(&legacy_key_name) {
        db.write_kvp(key_name, installation_id.clone()).await?;
        db.delete_kvp(legacy_key_name).await?;
        return Ok(IdType::Existing(installation_id));
    }

    if let Ok(Some(installation_id)) = db.read_kvp(&key_name) {
        return Ok(IdType::Existing(installation_id));
    }

    let installation_id = Uuid::new_v4().to_string();

    db.write_kvp(key_name, installation_id.clone()).await?;

    Ok(IdType::New(installation_id))
}

pub(crate) async fn restore_or_create_workspace(
    app_state: Arc<AppState>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let kvp = cx.update(|cx| KeyValueStore::global(cx));
    if let Some(multi_workspaces) = restorable_workspaces(cx, &app_state).await? {
        let mut error_count = 0;
        for multi_workspace in multi_workspaces {
            let result = match &multi_workspace.active_workspace.location {
                SerializedWorkspaceLocation::Local => {
                    restore_multiworkspace(multi_workspace, app_state.clone(), cx)
                        .await
                        .map(|_| ())
                }
                SerializedWorkspaceLocation::Remote(connection_options) => {
                    let mut connection_options = connection_options.clone();
                    if let RemoteConnectionOptions::Ssh(options) = &mut connection_options {
                        cx.update(|cx| {
                            RemoteSettings::get_global(cx)
                                .fill_connection_options_from_settings(options)
                        });
                    }

                    let paths = multi_workspace
                        .active_workspace
                        .paths
                        .paths()
                        .iter()
                        .map(PathBuf::from)
                        .collect::<Vec<_>>();
                    let state = multi_workspace.state.clone();
                    async {
                        let window = open_remote_project(
                            connection_options,
                            paths,
                            app_state.clone(),
                            workspace::OpenOptions {
                                // Each saved window must retain its own project roots,
                                // even when some roots also appear in another window.
                                workspace_matching: workspace::WorkspaceMatching::None,
                                ..Default::default()
                            },
                            cx,
                        )
                        .await?;
                        workspace::apply_restored_multiworkspace_state(
                            window,
                            &state,
                            app_state.fs.clone(),
                            cx,
                        )
                        .await;
                        Ok::<(), anyhow::Error>(())
                    }
                    .await
                }
            };

            if let Err(error) = result {
                log::error!("Failed to restore workspace: {error:#}");
                error_count += 1;
            }
        }

        if error_count > 0 {
            let message = restore_errors_message(error_count);

            // Try to find an active workspace to show the toast
            let toast_shown = cx.update(|cx| show_toast_in_active_workspace(&message, cx));

            // If we couldn't show a toast (no windows opened successfully),
            // open a fallback empty workspace and show the error there
            if !toast_shown {
                log::error!("All workspace restorations failed. Opening fallback empty workspace.");
                cx.update(|cx| {
                    workspace::open_new(
                        Default::default(),
                        app_state.clone(),
                        cx,
                        |workspace, _window, cx| {
                            workspace.show_toast(
                                Toast::new(NotificationId::unique::<()>(), message),
                                cx,
                            );
                        },
                    )
                })
                .await?;
            }
        }

        // If the user cancelled a failed remote connection at startup,
        // open_remote_project returns Ok but removes the window, so error_count
        // stays 0 and the toast fallback above does not trigger. Without this
        // check, Zed would exit silently.
        if cx.update(|cx| cx.windows().is_empty()) {
            cx.update(|cx| {
                workspace::open_new(
                    Default::default(),
                    app_state.clone(),
                    cx,
                    |workspace, window, cx| {
                        let restore_on_startup =
                            WorkspaceSettings::get_global(cx).restore_on_startup;
                        match restore_on_startup {
                            workspace::RestoreOnStartupBehavior::Launchpad => {}
                            _ => {
                                Editor::new_file(workspace, &Default::default(), window, cx);
                            }
                        }
                    },
                )
            })
            .await?;
        }
    } else if matches!(kvp.read_kvp(FIRST_OPEN), Ok(None)) {
        cx.update(|cx| show_onboarding_view(app_state, cx)).await?;
    } else {
        cx.update(|cx| {
            workspace::open_new(
                Default::default(),
                app_state,
                cx,
                |workspace, window, cx| {
                    let restore_on_startup = WorkspaceSettings::get_global(cx).restore_on_startup;
                    match restore_on_startup {
                        workspace::RestoreOnStartupBehavior::Launchpad => {}
                        _ => {
                            Editor::new_file(workspace, &Default::default(), window, cx);
                        }
                    }
                },
            )
        })
        .await?;
    }

    Ok(())
}

async fn restorable_workspaces(
    cx: &mut AsyncApp,
    app_state: &Arc<AppState>,
) -> anyhow::Result<Option<Vec<workspace::SerializedMultiWorkspace>>> {
    #[cfg(test)]
    if FAIL_RESTORABLE_WORKSPACES_HOOK.with(Cell::get) {
        anyhow::bail!("injected saved workspace database read failure");
    }

    let Some(locations) = restorable_workspace_locations(cx, app_state).await? else {
        return Ok(None);
    };
    Ok(Some(cx.update(|cx| {
        workspace::read_serialized_multi_workspaces(locations, cx)
    })))
}

pub(crate) async fn restorable_workspace_locations(
    cx: &mut AsyncApp,
    app_state: &Arc<AppState>,
) -> anyhow::Result<Option<Vec<SessionWorkspace>>> {
    let (mut restore_behavior, db) = cx.update(|cx| {
        (
            WorkspaceSettings::get(None, cx).restore_on_startup,
            workspace::WorkspaceDb::global(cx),
        )
    });

    let session_handle = app_state.session.clone();
    let (last_session_id, last_session_window_stack) = cx.update(|cx| {
        let session = session_handle.read(cx);

        (
            session.last_session_id().map(|id| id.to_string()),
            session.last_session_window_stack(),
        )
    });

    if last_session_id.is_none()
        && matches!(
            restore_behavior,
            workspace::RestoreOnStartupBehavior::LastSession
        )
    {
        restore_behavior = workspace::RestoreOnStartupBehavior::LastWorkspace;
    }

    match restore_behavior {
        workspace::RestoreOnStartupBehavior::LastWorkspace => {
            workspace::last_opened_workspace_location(&db, app_state.fs.as_ref())
                .await
                .map(|location| {
                    location.map(|(workspace_id, location, paths)| {
                        vec![SessionWorkspace {
                            workspace_id,
                            location,
                            paths,
                            window_id: None,
                        }]
                    })
                })
        }
        workspace::RestoreOnStartupBehavior::LastSession => {
            if let Some(last_session_id) = last_session_id {
                let ordered = last_session_window_stack.is_some();

                let mut locations = workspace::last_session_workspace_locations(
                    &db,
                    &last_session_id,
                    last_session_window_stack,
                    app_state.fs.as_ref(),
                )
                .await?;

                // Since last_session_window_order returns the windows ordered front-to-back
                // we need to open the window that was frontmost last.
                if ordered {
                    locations.reverse();
                }

                Ok(Some(locations))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

fn init_paths() -> HashMap<io::ErrorKind, Vec<&'static Path>> {
    [
        paths::config_dir(),
        paths::extensions_dir(),
        paths::languages_dir(),
        paths::debug_adapters_dir(),
        paths::database_dir(),
        paths::logs_dir(),
        paths::temp_dir(),
        paths::hang_traces_dir(),
    ]
    .into_iter()
    .fold(HashMap::default(), |mut errors, path| {
        if let Err(e) = std::fs::create_dir_all(path) {
            errors.entry(e.kind()).or_insert_with(Vec::new).push(path);
        }
        errors
    })
}

pub(crate) static FORCE_CLI_MODE: LazyLock<bool> = LazyLock::new(|| {
    let env_var = std::env::var(FORCE_CLI_MODE_ENV_VAR_NAME).ok().is_some();
    unsafe { std::env::remove_var(FORCE_CLI_MODE_ENV_VAR_NAME) };
    env_var
});

fn stdout_is_a_pty() -> bool {
    !*FORCE_CLI_MODE && io::stdout().is_terminal()
}

#[derive(Parser, Debug)]
#[command(name = "zed", disable_version_flag = true, max_term_width = 100)]
struct Args {
    /// A sequence of space-separated paths or urls that you want to open.
    ///
    /// Use `path:line:row` syntax to open a file at a specific location.
    /// Non-existing paths and directories will ignore `:line:row` suffix.
    ///
    /// URLs can either be `file://` or `zed://` scheme, or relative to <https://zed.dev>.
    paths_or_urls: Vec<String>,

    /// Pairs of file paths to diff. Can be specified multiple times.
    /// When directories are provided, recurses into them and shows all changed files in a single multi-diff view.
    #[arg(long, action = clap::ArgAction::Append, num_args = 2, value_names = ["OLD_PATH", "NEW_PATH"])]
    diff: Vec<String>,

    /// Sets a custom directory for all user data (e.g., database, extensions, logs).
    ///
    /// This overrides the default platform-specific data directory location.
    /// On macOS, the default is `~/Library/Application Support/Zed`.
    /// On Linux/FreeBSD, the default is `$XDG_DATA_HOME/zed`.
    /// On Windows, the default is `%LOCALAPPDATA%\Zed`.
    #[arg(long, value_name = "DIR", verbatim_doc_comment)]
    user_data_dir: Option<String>,

    /// The username and WSL distribution to use when opening paths. If not specified,
    /// Zed will attempt to open the paths directly.
    ///
    /// The username is optional, and if not specified, the default user for the distribution
    /// will be used.
    ///
    /// Example: `me@Ubuntu` or `Ubuntu`.
    ///
    /// WARN: You should not fill in this field by hand.
    #[cfg(target_os = "windows")]
    #[arg(long, value_name = "USER@DISTRO")]
    wsl: Option<String>,

    /// Open the project in a dev container.
    ///
    /// Automatically triggers "Reopen in Dev Container" if a `.devcontainer/`
    /// configuration is found in the project directory.
    #[arg(long)]
    dev_container: bool,

    /// Instructs zed to run as a dev server on this machine. (not implemented)
    #[arg(long)]
    dev_server_token: Option<String>,

    /// Prints system specs.
    ///
    /// Useful for submitting issues on GitHub when encountering a bug that
    /// prevents Zed from starting, so you can't run `zed: copy system specs to
    /// clipboard`
    #[arg(long)]
    system_specs: bool,

    /// Used for recording minidumps on crashes by having Zed run a separate
    /// process communicating over a socket.
    #[arg(long, hide = true)]
    crash_handler: Option<PathBuf>,

    /// Run zed in the foreground, only used on Windows, to match the behavior on macOS.
    #[arg(long)]
    #[cfg(target_os = "windows")]
    #[arg(hide = true)]
    foreground: bool,

    /// The dock action to perform. This is used on Windows only.
    #[arg(long)]
    #[cfg(target_os = "windows")]
    #[arg(hide = true)]
    dock_action: Option<usize>,

    /// Used for SSH/Git password authentication, to remove the need for netcat as a dependency,
    /// by having Zed act like netcat communicating over a Unix socket.
    #[arg(long)]
    #[cfg(not(target_os = "windows"))]
    #[arg(hide = true)]
    askpass: Option<String>,

    #[arg(long, hide = true)]
    dump_all_actions: bool,

    /// Output current environment variables as JSON to stdout
    #[arg(long, hide = true)]
    printenv: bool,

    /// Record an ETW trace. Must be run as administrator.
    #[cfg(target_os = "windows")]
    #[arg(long, hide = true)]
    record_etw_trace: bool,

    /// The PID of the Zed process to trace for heap analysis.
    #[cfg(target_os = "windows")]
    #[arg(long, hide = true)]
    etw_zed_pid: Option<u32>,

    /// Unix socket path for IPC with the parent Zed process.
    #[cfg(target_os = "windows")]
    #[arg(long, hide = true)]
    etw_socket: Option<PathBuf>,
}

#[derive(Clone, Debug)]
enum IdType {
    New(String),
    Existing(String),
}

impl ToString for IdType {
    fn to_string(&self) -> String {
        match self {
            IdType::New(id) | IdType::Existing(id) => id.clone(),
        }
    }
}

fn parse_url_arg(arg: &str, cx: &App) -> String {
    match std::fs::canonicalize(Path::new(&arg)) {
        Ok(path) => format!("file://{}", path.display()),
        Err(_) => {
            if arg.starts_with("file://")
                || arg.starts_with("zed://")
                || arg.starts_with("zed-cli://")
                || arg.starts_with("ssh://")
                || parse_zed_link(arg, cx).is_some()
            {
                arg.into()
            } else {
                format!("file://{arg}")
            }
        }
    }
}

fn load_embedded_fonts(cx: &App) {
    let asset_source = cx.asset_source();
    let font_paths = asset_source.list("fonts").unwrap();
    let embedded_fonts = Mutex::new(Vec::new());
    let executor = cx.background_executor();

    cx.foreground_executor().block_on(executor.scoped(|scope| {
        for font_path in &font_paths {
            if !font_path.ends_with(".ttf") {
                continue;
            }

            scope.spawn(async {
                let font_bytes = asset_source.load(font_path).unwrap().unwrap();
                embedded_fonts.lock().push(font_bytes);
            });
        }
    }));

    cx.text_system()
        .add_fonts(embedded_fonts.into_inner())
        .unwrap();
}

#[cfg(target_os = "linux")]
fn prewarm_fonts(cx: &mut App) {
    let theme_settings = theme::theme_settings(cx);
    let ui_font = theme_settings.ui_font(cx).clone();
    let buffer_font = theme_settings.buffer_font(cx).clone();
    let mut fonts = vec![ui_font.clone(), buffer_font.clone()];
    let mut add_variant = |base_font: &gpui::Font, weight, style| {
        let mut font = base_font.clone();
        font.weight = weight;
        font.style = style;
        fonts.push(font);
    };

    for weight in [
        gpui::FontWeight::MEDIUM,
        gpui::FontWeight::SEMIBOLD,
        gpui::FontWeight::BOLD,
    ] {
        add_variant(&ui_font, weight, gpui::FontStyle::Normal);
    }
    add_variant(&ui_font, gpui::FontWeight::NORMAL, gpui::FontStyle::Italic);
    add_variant(
        &buffer_font,
        gpui::FontWeight::BOLD,
        gpui::FontStyle::Normal,
    );
    add_variant(
        &buffer_font,
        gpui::FontWeight::NORMAL,
        gpui::FontStyle::Italic,
    );
    add_variant(
        &buffer_font,
        gpui::FontWeight::BOLD,
        gpui::FontStyle::Italic,
    );

    let text_system = cx.text_system().clone();
    cx.background_spawn(async move {
        text_system.prewarm_fonts(&fonts);
    })
    .detach();
}

/// Spawns a background task to load the user themes from the themes directory.
fn load_user_themes_in_background(fs: Arc<dyn fs::Fs>, cx: &mut App) {
    cx.spawn({
        let fs = fs.clone();
        async move |cx| {
            let theme_registry = cx.update(|cx| ThemeRegistry::global(cx));
            let themes_dir = paths::themes_dir().as_ref();
            match fs
                .metadata(themes_dir)
                .await
                .ok()
                .flatten()
                .map(|m| m.is_dir)
            {
                Some(is_dir) => {
                    anyhow::ensure!(is_dir, "Themes dir path {themes_dir:?} is not a directory")
                }
                None => {
                    fs.create_dir(themes_dir).await.with_context(|| {
                        format!("Failed to create themes dir at path {themes_dir:?}")
                    })?;
                }
            }

            let mut theme_paths = fs
                .read_dir(themes_dir)
                .await
                .with_context(|| format!("reading themes from {themes_dir:?}"))?;

            while let Some(theme_path) = theme_paths.next().await {
                let Some(theme_path) = theme_path.log_err() else {
                    continue;
                };
                let Some(bytes) = fs
                    .load_bytes(&theme_path)
                    .await
                    .with_context(|| format!("loading theme bytes from {theme_path:?}"))
                    .log_err()
                else {
                    continue;
                };

                load_user_theme(&theme_registry, &bytes).log_err();
            }

            cx.update(theme_settings::reload_theme);
            anyhow::Ok(())
        }
    })
    .detach_and_log_err(cx);
}

/// Spawns a background task to watch the themes directory for changes.
fn watch_themes(fs: Arc<dyn fs::Fs>, cx: &mut App) {
    use std::time::Duration;
    cx.spawn(async move |cx| {
        let (mut events, _) = fs
            .watch(paths::themes_dir(), Duration::from_millis(100))
            .await;

        while let Some(paths) = events.next().await {
            for event in paths {
                if fs
                    .metadata(&event.path)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|m| !m.is_dir)
                {
                    let theme_registry = cx.update(|cx| ThemeRegistry::global(cx));
                    if let Some(bytes) = fs
                        .load_bytes(&event.path)
                        .await
                        .with_context(|| format!("loading theme bytes from {:?}", event.path))
                        .log_err()
                        && load_user_theme(&theme_registry, &bytes).log_err().is_some()
                    {
                        cx.update(theme_settings::reload_theme);
                    }
                }
            }
        }
    })
    .detach()
}

#[cfg(debug_assertions)]
fn watch_languages(fs: Arc<dyn fs::Fs>, languages: Arc<LanguageRegistry>, cx: &mut App) {
    use std::time::Duration;

    cx.background_spawn(async move {
        let languages_src = Path::new("crates/grammars/src");
        let Some(languages_src) = fs.canonicalize(languages_src).await.log_err() else {
            return;
        };

        let (mut events, watcher) = fs.watch(&languages_src, Duration::from_millis(100)).await;

        // add subdirectories since fs.watch is not recursive on Linux
        if let Some(mut paths) = fs.read_dir(&languages_src).await.log_err() {
            while let Some(path) = paths.next().await {
                if let Some(path) = path.log_err()
                    && fs.is_dir(&path).await
                {
                    watcher.add(&path).log_err();
                }
            }
        }

        while let Some(event) = events.next().await {
            let has_language_file = event
                .iter()
                .any(|event| event.path.extension().is_some_and(|ext| ext == "scm"));
            if has_language_file {
                languages.reload();
            }
        }
    })
    .detach();
}

fn dump_all_gpui_actions() {
    #[derive(Debug, serde::Serialize)]
    struct ActionDef {
        name: &'static str,
        human_name: String,
        schema: Option<serde_json::Value>,
        deprecated_aliases: &'static [&'static str],
        deprecation_message: Option<&'static str>,
        documentation: Option<&'static str>,
    }
    let mut generator = settings::KeymapFile::action_schema_generator();
    let mut actions = gpui::generate_list_of_all_registered_actions()
        .map(|action| {
            let schema = (action.json_schema)(&mut generator)
                .map(|s| serde_json::to_value(s).expect("Failed to serialize action schema"));
            ActionDef {
                name: action.name,
                human_name: command_palette::humanize_action_name(action.name),
                schema,
                deprecated_aliases: action.deprecated_aliases,
                deprecation_message: action.deprecation_message,
                documentation: action.documentation,
            }
        })
        .collect::<Vec<ActionDef>>();

    actions.sort_by_key(|a| a.name);

    let schema_definitions = serde_json::to_value(generator.definitions())
        .expect("Failed to serialize schema definitions");

    let output = serde_json::json!({
        "actions": actions,
        "schema_definitions": schema_definitions,
    });

    io::Write::write(
        &mut std::io::stdout(),
        serde_json::to_string_pretty(&output).unwrap().as_bytes(),
    )
    .unwrap();
}

#[cfg(target_os = "windows")]
fn check_for_conpty_dll() {
    use windows::{
        Win32::{Foundation::FreeLibrary, System::LibraryLoader::LoadLibraryW},
        core::w,
    };

    if let Ok(hmodule) = unsafe { LoadLibraryW(w!("conpty.dll")) } {
        unsafe {
            FreeLibrary(hmodule)
                .context("Failed to free conpty.dll")
                .log_err();
        }
    } else {
        log::warn!("Failed to load conpty.dll. Terminal will work with reduced functionality.");
    }
}
