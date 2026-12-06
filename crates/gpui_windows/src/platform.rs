use std::{
    cell::{Cell, RefCell},
    ffi::{OsStr, OsString},
    os::windows::ffi::{OsStrExt as _, OsStringExt as _},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context as _, Result, anyhow};
use futures::channel::oneshot::Receiver;
use gpui_util::{ResultExt, get_powershell, new_std_command};
use itertools::Itertools;
use parking_lot::RwLock;
use smallvec::SmallVec;
use windows::{
    UI::ViewManagement::UISettings,
    Win32::{
        Foundation::*,
        Security::Credentials::*,
        System::{
            Com::*,
            Ole::*,
            Power::*,
            SystemInformation::*,
            SystemServices::{GUID_POWER_SAVING_STATUS, POWER_REQUEST_CONTEXT_VERSION},
            Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0},
        },
        UI::{Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
    core::*,
};

use crate::graphics::{GraphicsSession, WINDOWING_REQUIRES_D3D11};
use crate::*;
use gpui::*;
use windows::Win32::Graphics::Gdi::{RDW_INVALIDATE, RedrawWindow};

struct TrackedWindow {
    handle: SafeHwnd,
    frame_signal: Arc<PlatformFrameSignal>,
    /// Whether the window was presentable at the last vsync. Only the vsync
    /// thread uses it.
    presentable: AtomicBool,
}

impl TrackedWindow {
    fn as_raw(&self) -> HWND {
        self.handle.as_raw()
    }
}

pub struct WindowsPlatform {
    inner: Rc<WindowsPlatformInner>,
    raw_window_handles: Arc<RwLock<SmallVec<[TrackedWindow; 4]>>>,
    /// The windowing mode to start in, applied when `run` starts. Windowed when unset.
    initial_windowing: RefCell<Option<WindowingRequest>>,
    /// Set to stop the current `VSyncProvider` thread, which runs while windowed.
    vsync_stop: RefCell<Option<Arc<AtomicBool>>>,
    // The below members will never change throughout the entire lifecycle of the app.
    /// Created with `headless()`: never windowed, and without a real text system.
    headless: bool,
    icon: HICON,
    background_executor: BackgroundExecutor,
    foreground_executor: ForegroundExecutor,
    text_system: Arc<dyn PlatformTextSystem>,
    drop_target_helper: Option<IDropTargetHelper>,
    handle: HWND,
    suspend_resume_notification: RefCell<Option<HPOWERNOTIFY>>,
    power_saving_notification: RefCell<Option<HPOWERNOTIFY>>,
    disable_direct_composition: bool,
    windows_build_number: u32,
    has_package_identity: bool,
    app_identity: RefCell<Option<(String, String)>>,
    system_notifications: RefCell<SystemNotificationState>,
}

pub(crate) struct WindowsPlatformInner {
    state: WindowsPlatformState,
    raw_window_handles: std::sync::Weak<RwLock<SmallVec<[TrackedWindow; 4]>>>,
    // The below members will never change throughout the entire lifecycle of the app.
    validation_number: usize,
    main_receiver: PriorityQueueReceiver<RunnableVariant>,
    dispatcher: Arc<WindowsDispatcher>,
}

pub(crate) struct WindowsPlatformState {
    callbacks: PlatformCallbacks,
    menus: RefCell<Vec<OwnedMenu>>,
    jump_list: RefCell<JumpList>,
    // NOTE: standard cursor handles don't need to close.
    pub(crate) current_cursor: Cell<Option<HCURSOR>>,
    /// Shared with each window so `WM_SETCURSOR` can read it directly.
    pub(crate) cursor_visible: Arc<AtomicBool>,
    /// Shared with each window to coordinate draws across windows on the UI
    /// thread; see [`DrawCoordinator`].
    pub(crate) draw_coordinator: Rc<DrawCoordinator>,
    graphics: RefCell<Option<GraphicsSession>>,
    low_power_mode_enabled: Cell<bool>,
}

#[derive(Default)]
struct PlatformCallbacks {
    open_urls: Cell<Option<Box<dyn FnMut(Vec<String>)>>>,
    quit: Cell<Option<Box<dyn FnMut() -> bool>>>,
    reopen: Cell<Option<Box<dyn FnMut()>>>,
    app_menu_action: Cell<Option<Box<dyn FnMut(&dyn Action)>>>,
    will_open_app_menu: Cell<Option<Box<dyn FnMut()>>>,
    validate_app_menu_command: Cell<Option<Box<dyn FnMut(&dyn Action) -> bool>>>,
    keyboard_layout_change: Cell<Option<Box<dyn FnMut()>>>,
    system_sleep: Cell<Option<Box<dyn FnMut()>>>,
    system_wake: Cell<Option<Box<dyn FnMut()>>>,
    low_power_mode_change: Cell<Option<Box<dyn FnMut()>>>,
    displays_changed: Cell<Option<Box<dyn FnMut()>>>,
}

impl WindowsPlatformState {
    fn new() -> Self {
        let callbacks = PlatformCallbacks::default();
        let jump_list = JumpList::new();
        let current_cursor = load_cursor(CursorStyle::Arrow);

        Self {
            callbacks,
            jump_list: RefCell::new(jump_list),
            current_cursor: Cell::new(current_cursor),
            cursor_visible: Arc::new(AtomicBool::new(true)),
            draw_coordinator: Rc::new(DrawCoordinator::new()),
            graphics: RefCell::new(None),
            low_power_mode_enabled: Cell::new(false),
            menus: RefCell::new(Vec::new()),
        }
    }
}

struct PowerRequest {
    handle: HANDLE,
    // `PowerCreateRequest` retains a pointer into the reason string for the
    // lifetime of the handle, so the UTF-16 buffer must outlive the request.
    _reason: Vec<u16>,
}

unsafe impl Send for PowerRequest {}

impl PowerRequest {
    fn prevent_idle_sleep(reason: &str) -> Result<Self> {
        let mut reason = reason.encode_utf16().chain([0]).collect::<Vec<_>>();
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: PWSTR(reason.as_mut_ptr()),
            },
        };
        let handle = unsafe { PowerCreateRequest(&context) }
            .context("Failed to create a Windows power request")?;
        if let Err(error) = unsafe { PowerSetRequest(handle, PowerRequestSystemRequired) } {
            unsafe { CloseHandle(handle) }
                .context("Failed to close the Windows power request")
                .log_err();
            return Err(error).context("Failed to set the Windows power request");
        }
        Ok(Self {
            handle,
            _reason: reason,
        })
    }
}

impl Drop for PowerRequest {
    fn drop(&mut self) {
        unsafe { PowerClearRequest(self.handle, PowerRequestSystemRequired) }
            .context("Failed to clear the Windows power request")
            .log_err();
        unsafe { CloseHandle(self.handle) }
            .context("Failed to close the Windows power request")
            .log_err();
    }
}

impl WindowsPlatform {
    pub fn new(headless: bool) -> Result<Self> {
        anyhow::ensure!(
            headless || cfg!(feature = "d3d11"),
            WINDOWING_REQUIRES_D3D11
        );
        unsafe {
            OleInitialize(None).context("unable to initialize Windows OLE")?;
        }
        // A platform that can become windowed needs the real text system from the start: the app
        // keeps the one it's created with.
        let text_system: Arc<dyn PlatformTextSystem> = if !headless {
            Arc::new(DirectWriteTextSystem::new().context("Error creating DirectWriteTextSystem")?)
        } else {
            Arc::new(gpui::NoopTextSystem::new())
        };

        let (main_sender, main_receiver) = PriorityQueueReceiver::new();
        let validation_number = if usize::BITS == 64 {
            rand::random::<u64>() as usize
        } else {
            rand::random::<u32>() as usize
        };
        let raw_window_handles = Arc::new(RwLock::new(SmallVec::new()));

        register_platform_window_class();
        let mut context = PlatformWindowCreateContext {
            inner: None,
            raw_window_handles: Arc::downgrade(&raw_window_handles),
            validation_number,
            main_sender: Some(main_sender),
            main_receiver: Some(main_receiver),
            dispatcher: None,
        };
        // A hidden top-level window rather than a message-only one, since only
        // top-level windows receive system broadcasts such as `WM_DISPLAYCHANGE`
        // and `WM_ENDSESSION`, which the app needs even with no windows open.
        let result = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                PLATFORM_WINDOW_CLASS_NAME,
                None,
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                Some(&raw const context as *const _),
            )
        };
        let inner = context
            .inner
            .take()
            .context("CreateWindowExW did not run correctly")??;
        let mut power_status = SYSTEM_POWER_STATUS::default();
        match unsafe { GetSystemPowerStatus(&mut power_status) } {
            Ok(()) => inner
                .state
                .low_power_mode_enabled
                .set(power_status.SystemStatusFlag == 1),
            Err(error) => log::warn!("Failed to query Windows battery saver status: {error}"),
        }
        let dispatcher = context
            .dispatcher
            .take()
            .context("CreateWindowExW did not run correctly")?;
        let handle = result?;

        let disable_direct_composition = std::env::var("GPUI_DISABLE_DIRECT_COMPOSITION")
            .is_ok_and(|value| value == "true" || value == "1");
        let background_executor = BackgroundExecutor::new(dispatcher.clone());
        let foreground_executor = ForegroundExecutor::new(dispatcher);
        let system_notifications = SystemNotificationState::new(&foreground_executor);

        let drop_target_helper: Option<IDropTargetHelper> = if !headless {
            Some(unsafe {
                CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER)
                    .context("Error creating drop target helper.")?
            })
        } else {
            None
        };
        let icon = if !headless {
            load_icon().unwrap_or_default()
        } else {
            HICON::default()
        };

        Ok(Self {
            inner,
            handle,
            raw_window_handles,
            initial_windowing: RefCell::new(None),
            vsync_stop: RefCell::new(None),
            headless,
            icon,
            background_executor,
            foreground_executor,
            text_system,
            suspend_resume_notification: RefCell::new(None),
            power_saving_notification: RefCell::new(None),
            disable_direct_composition,
            windows_build_number: windows_build_number(),
            has_package_identity: has_package_identity(),
            drop_target_helper,
            app_identity: RefCell::new(None),
            system_notifications: RefCell::new(system_notifications),
        })
    }

    pub(crate) fn window_from_hwnd(&self, hwnd: HWND) -> Option<Rc<WindowsWindowInner>> {
        self.inner.window_from_hwnd(hwnd)
    }

    #[inline]
    fn post_message(&self, message: u32, wparam: WPARAM, lparam: LPARAM) {
        self.raw_window_handles
            .read()
            .iter()
            .for_each(|handle| unsafe {
                PostMessageW(Some(handle.as_raw()), message, wparam, lparam).log_err();
            });
    }

    fn generate_creation_info(&self) -> Result<WindowCreationInfo> {
        let graphics = self
            .inner
            .state
            .graphics
            .borrow()
            .clone()
            .context("cannot open windows while headless")?;
        Ok(WindowCreationInfo {
            icon: self.icon,
            executor: self.foreground_executor.clone(),
            current_cursor: self.inner.state.current_cursor.get(),
            cursor_visible: self.inner.state.cursor_visible.clone(),
            drop_target_helper: self
                .drop_target_helper
                .clone()
                .context("Windows drag-and-drop helper is unavailable")?,
            validation_number: self.inner.validation_number,
            main_receiver: self.inner.main_receiver.clone(),
            platform_window_handle: self.handle,
            platform: Rc::downgrade(&self.inner),
            windows_build_number: self.windows_build_number,
            graphics,
            draw_coordinator: self.inner.state.draw_coordinator.clone(),
        })
    }

    fn set_dock_menus(&self, menus: Vec<MenuItem>) {
        let mut actions = Vec::new();
        menus.into_iter().for_each(|menu| {
            if let Some(dock_menu) = DockMenuItem::new(menu).log_err() {
                actions.push(dock_menu);
            }
        });
        self.inner.state.jump_list.borrow_mut().dock_menus = actions;
        let borrow = self.inner.state.jump_list.borrow();
        let dock_menus = borrow
            .dock_menus
            .iter()
            .map(|menu| (menu.name.clone(), menu.description.clone()))
            .collect::<Vec<_>>();
        let recent_workspaces = borrow.recent_workspaces.clone();
        self.background_executor
            .spawn(async move {
                update_jump_list(&recent_workspaces, &dock_menus).log_err();
            })
            .detach();
    }

    fn update_jump_list(
        &self,
        menus: Vec<MenuItem>,
        entries: Vec<SmallVec<[PathBuf; 2]>>,
    ) -> Task<Vec<SmallVec<[PathBuf; 2]>>> {
        let mut actions = Vec::new();
        menus.into_iter().for_each(|menu| {
            if let Some(dock_menu) = DockMenuItem::new(menu).log_err() {
                actions.push(dock_menu);
            }
        });
        let mut jump_list = self.inner.state.jump_list.borrow_mut();
        jump_list.dock_menus = actions;
        jump_list.recent_workspaces = entries.into();
        let dock_menus = jump_list
            .dock_menus
            .iter()
            .map(|menu| (menu.name.clone(), menu.description.clone()))
            .collect::<Vec<_>>();
        let recent_workspaces = jump_list.recent_workspaces.clone();
        self.background_executor.spawn(async move {
            update_jump_list(&recent_workspaces, &dock_menus)
                .log_err()
                .unwrap_or_default()
        })
    }

    fn find_current_active_window(&self) -> Option<HWND> {
        let active_window_hwnd = unsafe { GetActiveWindow() };
        if active_window_hwnd.is_invalid() {
            return None;
        }
        self.raw_window_handles
            .read()
            .iter()
            .find(|hwnd| hwnd.as_raw() == active_window_hwnd)
            .map(|hwnd| hwnd.as_raw())
    }

    fn is_windowed(&self) -> bool {
        self.inner.state.graphics.borrow().is_some()
    }

    /// Connects in the initial windowing mode, before the app finishes launching.
    ///
    /// # Panics
    ///
    /// Panics if graphics can't be initialized, since the app can't start. Starts headless if this
    /// process can't show windows, for example when started over SSH.
    fn connect_initially(&self) {
        let request = self
            .initial_windowing
            .borrow_mut()
            .take()
            .unwrap_or_else(|| WindowingRequest::Windowed(GraphicalEnvironment::detect()));
        let WindowingRequest::Windowed(environment) = request else {
            return;
        };
        if let Err(error) = check_can_show_windows(&environment) {
            log::info!("starting headless: {error:#}");
            return;
        }
        self.attach_gpu()
            .unwrap_or_else(|error| panic!("failed to initialize graphics: {error:#}"));
    }

    fn attach_gpu(&self) -> Result<()> {
        let graphics = GraphicsSession::new(self.disable_direct_composition)?;
        let platform_window: SafeHwnd = self.handle.into();
        let validation_number = WPARAM(self.inner.validation_number);
        let device_monitor = graphics.device_monitor(move |recovered| {
            // The UI thread must finish installing this borrowed snapshot before the
            // monitor resumes. Posting the pointer instead would outlive the borrow.
            unsafe {
                SendMessageW(
                    platform_window.as_raw(),
                    WM_GPUI_GPU_DEVICE_LOST,
                    Some(validation_number),
                    Some(LPARAM(std::ptr::from_ref(recovered) as isize)),
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
            unsafe {
                SendMessageW(
                    platform_window.as_raw(),
                    WM_GPUI_FORCE_UPDATE_WINDOW,
                    Some(validation_number),
                    None,
                );
            }
        });
        *self.inner.state.graphics.borrow_mut() = Some(graphics);
        self.begin_vsync_thread(device_monitor);
        Ok(())
    }

    /// Stops vsync and releases the graphics session. No window may be open.
    fn detach_gpu(&self) {
        if let Some(stop) = self.vsync_stop.borrow_mut().take() {
            // Not joined: the thread can be sending this thread a message. It exits after its
            // next vsync, and drops its reference to the devices then.
            stop.store(true, Ordering::Release);
        }
        self.inner.state.graphics.borrow_mut().take();
    }

    fn begin_vsync_thread(&self, mut device_monitor: impl FnMut() -> Result<()> + Send + 'static) {
        let stop = Arc::new(AtomicBool::new(false));
        *self.vsync_stop.borrow_mut() = Some(stop.clone());
        let validation_number = self.inner.validation_number;
        let all_windows = Arc::downgrade(&self.raw_window_handles);

        std::thread::Builder::new()
            .name("VSyncProvider".to_owned())
            .spawn(move || {
                let vsync_provider = VSyncProvider::new();
                loop {
                    let signal_source = vsync_provider.wait_for_vsync();
                    let signal_at = PlatformFrameSignal::capture(scheduler::Instant::now);
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if let Err(err) = device_monitor() {
                        panic!("Device lost: {err}");
                    }
                    let Some(all_windows) = all_windows.upgrade() else {
                        break;
                    };
                    for hwnd in all_windows.read().iter() {
                        let presentable = is_window_presentable(hwnd.as_raw());
                        if hwnd.presentable.swap(presentable, Ordering::Relaxed) != presentable {
                            unsafe {
                                PostMessageW(
                                    Some(hwnd.as_raw()),
                                    WM_GPUI_PRESENTABILITY_CHANGED,
                                    WPARAM(validation_number),
                                    LPARAM(0),
                                )
                            }
                            .log_err();
                        }
                        if let Some(signal_at) = signal_at {
                            if presentable {
                                hwnd.frame_signal.record(signal_at, signal_source);
                            } else {
                                // Hidden, minimized or cloaked windows may not
                                // paint until shown, so don't latch a signal.
                                hwnd.frame_signal.take();
                            }
                        }
                        unsafe {
                            RedrawWindow(Some(hwnd.as_raw()), None, None, RDW_INVALIDATE)
                                .ok()
                                .log_err();
                        }
                    }
                }
            })
            .unwrap();
    }
}

fn encode_restart_arguments(arguments: &[OsString]) -> OsString {
    // `Start-Process` accepts a single native command line, so quote each argument according to
    // the Windows argv parsing rules before passing the complete string through the environment.
    let mut encoded = Vec::new();

    for (index, argument) in arguments.iter().enumerate() {
        if index > 0 {
            encoded.push(b' ' as u16);
        }
        encoded.push(b'"' as u16);

        let mut backslash_count = 0;
        for code_unit in argument.encode_wide() {
            if code_unit == b'\\' as u16 {
                backslash_count += 1;
            } else {
                if code_unit == b'"' as u16 {
                    encoded.extend(std::iter::repeat_n(b'\\' as u16, backslash_count * 2 + 1));
                } else {
                    encoded.extend(std::iter::repeat_n(b'\\' as u16, backslash_count));
                }
                backslash_count = 0;
                encoded.push(code_unit);
            }
        }

        encoded.extend(std::iter::repeat_n(b'\\' as u16, backslash_count * 2));
        encoded.push(b'"' as u16);
    }

    OsString::from_wide(&encoded)
}

impl Platform for WindowsPlatform {
    fn platform_info(&self) -> gpui::PlatformInfo {
        gpui::PlatformInfo {
            os: gpui::OperatingSystem::Windows,
            target: gpui::PlatformTarget::Native,
        }
    }

    fn background_executor(&self) -> BackgroundExecutor {
        self.background_executor.clone()
    }

    fn foreground_executor(&self) -> ForegroundExecutor {
        self.foreground_executor.clone()
    }

    fn text_system(&self) -> Arc<dyn PlatformTextSystem> {
        self.text_system.clone()
    }

    fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        Box::new(
            WindowsKeyboardLayout::new()
                .log_err()
                .unwrap_or(WindowsKeyboardLayout::unknown()),
        )
    }

    fn keyboard_mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
        Rc::new(WindowsKeyboardMapper::new())
    }

    fn on_keyboard_layout_change(&self, callback: Box<dyn FnMut()>) {
        self.inner
            .state
            .callbacks
            .keyboard_layout_change
            .set(Some(callback));
    }

    fn on_thermal_state_change(&self, _callback: Box<dyn FnMut()>) {}

    fn thermal_state(&self) -> ThermalState {
        ThermalState::Nominal
    }

    fn prevent_idle_sleep(&self, reason: &str) -> Task<Result<ActivityGuard>> {
        Task::ready(
            PowerRequest::prevent_idle_sleep(reason)
                .map(|request| ActivityGuard::new(move || drop(request))),
        )
    }

    fn run(&self, on_finish_launching: Box<dyn 'static + FnOnce()>) {
        if !self.headless {
            self.connect_initially();
        }
        on_finish_launching();

        let mut msg = MSG::default();
        unsafe {
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                if !self.inner.translate_accelerator(&msg) {
                    _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }

        self.inner.with_callback(
            |callbacks| &callbacks.quit,
            |callback| {
                callback();
            },
        );
    }

    fn quit(&self) {
        self.foreground_executor()
            .spawn(async { unsafe { PostQuitMessage(0) } })
            .detach();
    }

    fn set_initial_windowing(&self, request: WindowingRequest) {
        *self.initial_windowing.borrow_mut() = Some(request);
    }

    fn request_windowing(&self, request: WindowingRequest) -> Task<Result<()>> {
        if self.headless {
            return Task::ready(Err(anyhow!(
                "a platform created headless can't switch windowing modes"
            )));
        }
        let windowed = self.is_windowed();
        Task::ready(match request {
            WindowingRequest::Headless if !windowed => Err(anyhow!("already headless")),
            WindowingRequest::Headless => {
                self.detach_gpu();
                Ok(())
            }
            WindowingRequest::Windowed(_) if windowed => Err(anyhow!("already windowed")),
            WindowingRequest::Windowed(environment) => {
                check_can_show_windows(&environment).and_then(|()| self.attach_gpu())
            }
        })
    }

    fn graphical_environment(&self) -> Option<GraphicalEnvironment> {
        self.is_windowed().then(GraphicalEnvironment::detect)
    }

    fn restart(&self, binary_path: Option<PathBuf>, arguments: Vec<OsString>) {
        let pid = std::process::id();
        let Some(app_path) = binary_path.or(self.app_path().log_err()) else {
            return;
        };
        let script = r#"
            $pidToWaitFor = $env:ZED_RESTART_PID
            $exePath = $env:ZED_RESTART_EXECUTABLE
            $argumentList = $env:ZED_RESTART_ARGUMENTS

            [Environment]::SetEnvironmentVariable("ZED_RESTART_PID", $null)
            [Environment]::SetEnvironmentVariable("ZED_RESTART_EXECUTABLE", $null)
            [Environment]::SetEnvironmentVariable("ZED_RESTART_ARGUMENTS", $null)

            while ($true) {
                $process = Get-Process -Id $pidToWaitFor -ErrorAction SilentlyContinue
                if (-not $process) {
                    if ([string]::IsNullOrEmpty($argumentList)) {
                        Start-Process -FilePath $exePath
                    } else {
                        Start-Process -FilePath $exePath -ArgumentList $argumentList
                    }
                    break
                }
                Start-Sleep -Seconds 0.1
            }
            "#;

        // Defer spawning to the foreground executor so it runs after the
        // current `AppCell` borrow is released. On Windows, `Command::spawn()`
        // can pump the Win32 message loop (via `CreateProcessW`), which
        // re-enters message handling possibly resulting in another mutable
        // borrow of the `AppCell` ending up with a double borrow panic
        let Some(powershell) = get_powershell() else {
            log::error!("failed to restart: PowerShell is unavailable");
            return;
        };
        self.foreground_executor
            .spawn(async move {
                let mut command = new_std_command(powershell);
                let arguments = encode_restart_arguments(&arguments);
                command
                    .arg("-command")
                    .arg(script)
                    .env("ZED_RESTART_PID", pid.to_string())
                    .env("ZED_RESTART_EXECUTABLE", app_path)
                    .env("ZED_RESTART_ARGUMENTS", arguments);
                #[allow(
                    clippy::disallowed_methods,
                    reason = "We are restarting ourselves, using std command thus is fine"
                )]
                let restart_process = command.spawn();

                match restart_process {
                    Ok(_) => unsafe { PostQuitMessage(0) },
                    Err(e) => log::error!("failed to spawn restart script: {:?}", e),
                }
            })
            .detach();
    }

    fn activate(&self, _ignoring_other_apps: bool) {}

    fn hide(&self) {}

    // todo(windows)
    fn hide_other_apps(&self) {
        unimplemented!()
    }

    // todo(windows)
    fn unhide_other_apps(&self) {
        unimplemented!()
    }

    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        WindowsDisplay::displays()
    }

    fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        WindowsDisplay::primary_monitor().map(|display| Rc::new(display) as Rc<dyn PlatformDisplay>)
    }

    fn on_displays_changed(&self, callback: Box<dyn FnMut()>) {
        self.inner
            .state
            .callbacks
            .displays_changed
            .set(Some(callback));
    }

    #[cfg(feature = "screen-capture")]
    fn is_screen_capture_supported(&self) -> bool {
        true
    }

    #[cfg(feature = "screen-capture")]
    fn screen_capture_sources(
        &self,
    ) -> futures::channel::oneshot::Receiver<Result<Vec<Rc<dyn ScreenCaptureSource>>>> {
        gpui::scap_screen_capture::scap_screen_sources(&self.foreground_executor)
    }

    fn active_window(&self) -> Option<AnyWindowHandle> {
        let active_window_hwnd = unsafe { GetActiveWindow() };
        self.window_from_hwnd(active_window_hwnd)
            .map(|inner| inner.handle)
    }

    fn open_window(
        &self,
        handle: AnyWindowHandle,
        options: WindowParams,
    ) -> Result<Box<dyn PlatformWindow>> {
        let window = WindowsWindow::new(handle, options, self.generate_creation_info()?)?;
        let handle = window.get_raw_handle();
        self.raw_window_handles.write().push(TrackedWindow {
            handle: handle.into(),
            frame_signal: window.state.frame_signal.clone(),
            presentable: AtomicBool::new(false),
        });

        Ok(Box::new(window))
    }

    fn window_appearance(&self) -> WindowAppearance {
        system_appearance().log_err().unwrap_or_default()
    }

    fn open_url(&self, url: &str) {
        if url.is_empty() {
            return;
        }
        let url_string = url.to_string();
        self.background_executor()
            .spawn(async move {
                open_target(&url_string)
                    .with_context(|| format!("Opening url: {}", url_string))
                    .log_err();
            })
            .detach();
    }

    fn on_open_urls(&self, callback: Box<dyn FnMut(Vec<String>)>) {
        self.inner.state.callbacks.open_urls.set(Some(callback));
    }

    fn prompt_for_paths(
        &self,
        options: PathPromptOptions,
    ) -> Receiver<Result<Option<Vec<PathBuf>>>> {
        let owner = self
            .find_current_active_window()
            .and_then(|hwnd| self.window_from_hwnd(hwnd))
            .map(|window| window.dialog_owner.clone());
        crate::dialog::show_dialog(owner, &self.foreground_executor, move |window| {
            file_open_dialog(options, Some(window))
        })
    }

    fn prompt_for_new_path(
        &self,
        directory: &Path,
        suggested_name: Option<&str>,
    ) -> Receiver<Result<Option<PathBuf>>> {
        let directory = directory.to_owned();
        let suggested_name = suggested_name.map(|s| s.to_owned());
        let owner = self
            .find_current_active_window()
            .and_then(|hwnd| self.window_from_hwnd(hwnd))
            .map(|window| window.dialog_owner.clone());
        crate::dialog::show_dialog(owner, &self.foreground_executor, move |window| {
            file_save_dialog(directory, suggested_name, Some(window))
        })
    }

    fn can_select_mixed_files_and_dirs(&self) -> bool {
        // The FOS_PICKFOLDERS flag toggles between "only files" and "only folders".
        false
    }

    fn reveal_path(&self, path: &Path) {
        if path.as_os_str().is_empty() {
            return;
        }
        let path = path.to_path_buf();
        self.background_executor()
            .spawn(async move {
                open_target_in_explorer(&path)
                    .with_context(|| format!("Revealing path {} in explorer", path.display()))
                    .log_err();
            })
            .detach();
    }

    fn open_with_system(&self, path: &Path) {
        if path.as_os_str().is_empty() {
            return;
        }
        let path = path.to_path_buf();
        self.background_executor()
            .spawn(async move {
                open_target(&path)
                    .with_context(|| format!("Opening {} with system", path.display()))
                    .log_err();
            })
            .detach();
    }

    fn on_quit(&self, callback: Box<dyn FnMut() -> bool>) {
        self.inner.state.callbacks.quit.set(Some(callback));
    }

    fn on_reopen(&self, callback: Box<dyn FnMut()>) {
        self.inner.state.callbacks.reopen.set(Some(callback));
    }

    fn on_system_sleep(&self, callback: Box<dyn FnMut()>) {
        self.inner.state.callbacks.system_sleep.set(Some(callback));
    }

    fn on_system_wake(&self, callback: Box<dyn FnMut()>) {
        self.inner.state.callbacks.system_wake.set(Some(callback));
        let mut notification = self.suspend_resume_notification.borrow_mut();
        if notification.is_none() {
            *notification = unsafe {
                // SAFETY: self.handle is the platform window receiving WM_POWERBROADCAST.
                RegisterSuspendResumeNotification(
                    HANDLE(self.handle.0),
                    DEVICE_NOTIFY_WINDOW_HANDLE,
                )
                .log_err()
            };
        }
    }

    fn power_mode(&self) -> PowerMode {
        if self.inner.state.low_power_mode_enabled.get() {
            PowerMode::LowPower
        } else {
            PowerMode::HighPower
        }
    }

    fn on_power_mode_change(&self, callback: Box<dyn FnMut()>) {
        self.inner
            .state
            .callbacks
            .low_power_mode_change
            .set(Some(callback));
        let mut notification = self.power_saving_notification.borrow_mut();
        if notification.is_none() {
            *notification = unsafe {
                RegisterPowerSettingNotification(
                    HANDLE(self.handle.0),
                    &GUID_POWER_SAVING_STATUS,
                    DEVICE_NOTIFY_WINDOW_HANDLE,
                )
                .log_err()
            };
        }
    }

    fn set_app_identity(&self, identifier: &str, name: &str) {
        // If the process has package identity, it's automatally granted an AUMID by the system.
        if self.has_package_identity {
            return;
        }

        let identifier_utf16 = windows::core::HSTRING::from(identifier);
        // SAFETY: `identifier_utf16` outlives the call and is null-terminated.
        if let Err(error) = unsafe {
            windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(
                windows::core::PCWSTR(identifier_utf16.as_ptr()),
            )
        } {
            log::warn!("failed to set the process AppUserModelID: {error}");
        }
        *self.app_identity.borrow_mut() = Some((identifier.to_string(), name.to_string()));
    }

    fn show_system_notification(&self, notification: gpui::SystemNotification) {
        let app_identity = self.app_identity.borrow().clone();
        self.system_notifications.borrow().show(
            self.has_package_identity,
            app_identity,
            notification,
        );
    }

    fn dismiss_system_notification(&self, tag: &str) -> Task<()> {
        self.system_notifications
            .borrow()
            .dismiss(&self.foreground_executor, tag)
    }

    fn on_system_notification_response(
        &self,
        callback: Box<dyn FnMut(gpui::SystemNotificationResponse)>,
    ) {
        self.system_notifications
            .borrow_mut()
            .on_response(&self.foreground_executor, callback);
    }

    fn set_menus(&self, menus: Vec<Menu>, _keymap: &Keymap) {
        *self.inner.state.menus.borrow_mut() = menus.into_iter().map(|menu| menu.owned()).collect();
    }

    fn get_menus(&self) -> Option<Vec<OwnedMenu>> {
        Some(self.inner.state.menus.borrow().clone())
    }

    fn set_dock_menu(&self, menus: Vec<MenuItem>, _keymap: &Keymap) {
        self.set_dock_menus(menus);
    }

    fn on_app_menu_action(&self, callback: Box<dyn FnMut(&dyn Action)>) {
        self.inner
            .state
            .callbacks
            .app_menu_action
            .set(Some(callback));
    }

    fn on_will_open_app_menu(&self, callback: Box<dyn FnMut()>) {
        self.inner
            .state
            .callbacks
            .will_open_app_menu
            .set(Some(callback));
    }

    fn on_validate_app_menu_command(&self, callback: Box<dyn FnMut(&dyn Action) -> bool>) {
        self.inner
            .state
            .callbacks
            .validate_app_menu_command
            .set(Some(callback));
    }

    fn app_path(&self) -> Result<PathBuf> {
        Ok(std::env::current_exe()?)
    }

    // todo(windows)
    fn path_for_auxiliary_executable(&self, _name: &str) -> Result<PathBuf> {
        anyhow::bail!("not yet implemented");
    }

    fn set_cursor_style(&self, style: CursorStyle) {
        let hcursor = load_cursor(style);
        if self.inner.state.current_cursor.get().map(|c| c.0) != hcursor.map(|c| c.0) {
            self.post_message(
                WM_GPUI_CURSOR_STYLE_CHANGED,
                WPARAM(self.inner.validation_number),
                LPARAM(hcursor.map_or(0, |c| c.0 as isize)),
            );
            self.inner.state.current_cursor.set(hcursor);
        }
    }

    fn hide_cursor_until_mouse_moves(&self) {
        if !self
            .inner
            .state
            .cursor_visible
            .swap(false, Ordering::Relaxed)
        {
            return;
        }

        for handle in self.raw_window_handles.read().iter() {
            let Some(window) = window_from_hwnd(handle.as_raw()) else {
                continue;
            };
            if window.state.hovered.get() {
                unsafe { SetCursor(None) };
                break;
            }
        }
    }

    fn is_cursor_visible(&self) -> bool {
        self.inner.state.cursor_visible.load(Ordering::Relaxed)
    }

    fn should_auto_hide_scrollbars(&self) -> bool {
        should_auto_hide_scrollbars().log_err().unwrap_or(false)
    }

    fn write_to_clipboard(&self, item: ClipboardItem) {
        write_to_clipboard(item);
    }

    fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        read_from_clipboard()
    }

    fn write_credentials(&self, url: &str, username: &str, password: &[u8]) -> Task<Result<()>> {
        let url = url.to_string();
        let username = username.to_string();
        let password = password.to_vec();
        self.background_executor().spawn(async move {
            write_credentials_sync(&url, &username, &password)
        })
    }

    fn read_credentials(&self, url: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
        let url = url.to_string();
        self.background_executor().spawn(async move {
            read_credentials_sync(&url)
        })
    }

    fn delete_credentials(&self, url: &str) -> Task<Result<()>> {
        let url = url.to_string();
        self.background_executor().spawn(async move {
            delete_credentials_sync(&url)
        })
    }

    fn register_url_scheme(&self, _: &str) -> Task<anyhow::Result<()>> {
        Task::ready(Err(anyhow!("register_url_scheme unimplemented")))
    }

    fn perform_dock_menu_action(&self, action: usize) {
        unsafe {
            PostMessageW(
                Some(self.handle),
                WM_GPUI_DOCK_MENU_ACTION,
                WPARAM(self.inner.validation_number),
                LPARAM(action as isize),
            )
            .log_err();
        }
    }

    fn update_jump_list(
        &self,
        menus: Vec<MenuItem>,
        entries: Vec<SmallVec<[PathBuf; 2]>>,
    ) -> Task<Vec<SmallVec<[PathBuf; 2]>>> {
        self.update_jump_list(menus, entries)
    }
}

impl WindowsPlatformInner {
    fn new(context: &mut PlatformWindowCreateContext) -> Result<Rc<Self>> {
        let state = WindowsPlatformState::new();
        Ok(Rc::new(Self {
            state,
            raw_window_handles: context.raw_window_handles.clone(),
            dispatcher: context
                .dispatcher
                .as_ref()
                .context("missing dispatcher")?
                .clone(),
            validation_number: context.validation_number,
            main_receiver: context
                .main_receiver
                .take()
                .context("missing main receiver")?,
        }))
    }

    fn window_from_hwnd(&self, hwnd: HWND) -> Option<Rc<WindowsWindowInner>> {
        self.raw_window_handles
            .upgrade()?
            .read()
            .iter()
            .find(|window| window.as_raw() == hwnd)
            .and_then(|window| window_from_hwnd(window.as_raw()))
    }

    fn translate_accelerator(&self, msg: &MSG) -> bool {
        if msg.message != WM_KEYDOWN && msg.message != WM_SYSKEYDOWN {
            return false;
        }

        self.window_from_hwnd(msg.hwnd)
            .is_some_and(|window| window.handle_keydown_msg(msg.wParam, msg.lParam) == Some(0))
    }

    /// Calls `project` to project to the corresponding callback field, removes it from callbacks, calls `f` with the callback and then puts the callback back.
    fn with_callback<T>(
        &self,
        project: impl Fn(&PlatformCallbacks) -> &Cell<Option<T>>,
        f: impl FnOnce(&mut T),
    ) {
        let callback = project(&self.state.callbacks).take();
        if let Some(mut callback) = callback {
            f(&mut callback);
            project(&self.state.callbacks).set(Some(callback));
        }
    }

    fn handle_msg(
        self: &Rc<Self>,
        handle: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let handled = match msg {
            WM_GPUI_TASK_DISPATCHED_ON_MAIN_THREAD
            | WM_GPUI_DOCK_MENU_ACTION
            | WM_GPUI_KEYBOARD_LAYOUT_CHANGED
            | WM_GPUI_DISPLAYS_CHANGED => self.handle_gpui_events(msg, wparam, lparam),
            #[cfg(feature = "d3d11")]
            WM_GPUI_FORCE_UPDATE_WINDOW | WM_GPUI_GPU_DEVICE_LOST => {
                self.handle_gpui_events(msg, wparam, lparam)
            }
            WM_POWERBROADCAST => self.handle_power_broadcast(wparam, lparam),
            WM_DISPLAYCHANGE => self.handle_display_change(handle),
            WM_QUERYENDSESSION => Some(1),
            WM_ENDSESSION if wparam.0 != 0 => self.handle_end_session(),
            _ => None,
        };
        if let Some(result) = handled {
            LRESULT(result)
        } else {
            unsafe { DefWindowProcW(handle, msg, wparam, lparam) }
        }
    }

    fn handle_gpui_events(&self, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<isize> {
        if wparam.0 != self.validation_number {
            log::error!("Wrong validation number while processing message: {message}");
            return None;
        }
        match message {
            #[cfg(feature = "d3d11")]
            WM_GPUI_FORCE_UPDATE_WINDOW => {
                self.broadcast_recovery_message(message, lparam);
                Some(0)
            }
            WM_GPUI_TASK_DISPATCHED_ON_MAIN_THREAD => self.run_foreground_task(),
            WM_GPUI_DOCK_MENU_ACTION => self.handle_dock_action_event(lparam.0 as _),
            WM_GPUI_KEYBOARD_LAYOUT_CHANGED => self.handle_keyboard_layout_change(),
            WM_GPUI_DISPLAYS_CHANGED => self.handle_displays_changed(),
            #[cfg(feature = "d3d11")]
            WM_GPUI_GPU_DEVICE_LOST => self.handle_device_lost(lparam),
            _ => unreachable!(),
        }
    }

    fn handle_display_change(&self, handle: HWND) -> Option<isize> {
        // Broadcasts can be delivered while the app is mid-update, e.g. inside a
        // COM call, so report the change from the message loop instead.
        unsafe {
            PostMessageW(
                Some(handle),
                WM_GPUI_DISPLAYS_CHANGED,
                WPARAM(self.validation_number),
                LPARAM(0),
            )
            .log_err();
        }
        Some(0)
    }

    fn handle_displays_changed(&self) -> Option<isize> {
        self.with_callback(
            |callbacks| &callbacks.displays_changed,
            |callback| callback(),
        );
        Some(0)
    }

    fn handle_end_session(&self) -> Option<isize> {
        let mut shutdown_completed = false;
        self.with_callback(
            |callbacks| &callbacks.quit,
            |callback| shutdown_completed = callback(),
        );
        log::logger().flush();
        if shutdown_completed {
            std::process::exit(0);
        }

        // Shutdown couldn't run synchronously, since the AppCell is already borrowed.
        // Windows may terminate the application as soon as we return from this handler, but if we post a WM_QUIT message now,
        // we may get to gracefully shut down the app before we're terminated by the OS.
        unsafe { PostQuitMessage(0) };
        Some(0)
    }

    pub(crate) fn unregister_window(&self, hwnd: HWND) {
        if let Some(windows) = self.raw_window_handles.upgrade() {
            windows.write().retain(|window| window.as_raw() != hwnd);
        }
    }

    #[inline]
    fn run_foreground_task(&self) -> Option<isize> {
        const MAIN_TASK_TIMEOUT: u128 = 10;

        let start = std::time::Instant::now();
        'tasks: loop {
            'timeout_loop: loop {
                if start.elapsed().as_millis() >= MAIN_TASK_TIMEOUT {
                    log::debug!("foreground task timeout reached");
                    // we spent our budget on gpui tasks, we likely have a lot of work queued so drain system events first to stay responsive
                    // then quit out of foreground work to allow us to process other gpui events first before returning back to foreground task work
                    // if we don't we might not for example process window quit events
                    let mut msg = MSG::default();
                    let process_message = |msg: &_| {
                        if !self.translate_accelerator(msg) {
                            _ = unsafe { TranslateMessage(msg) };
                            unsafe { DispatchMessageW(msg) };
                        }
                    };
                    let peek_msg = |msg: &mut _, msg_kind| unsafe {
                        PeekMessageW(msg, None, 0, 0, PM_REMOVE | msg_kind).as_bool()
                    };
                    // We need to process a paint message here as otherwise we will re-enter `run_foreground_task` before painting if we have work remaining.
                    // The reason for this is that windows prefers custom application message processing over system messages.
                    if peek_msg(&mut msg, PM_QS_PAINT) {
                        process_message(&msg);
                    }
                    while peek_msg(&mut msg, PM_QS_INPUT) {
                        process_message(&msg);
                    }
                    // Allow the main loop to process other gpui events before going back into `run_foreground_task`
                    unsafe {
                        if let Err(_) = PostMessageW(
                            Some(self.dispatcher.platform_window_handle.as_raw()),
                            WM_GPUI_TASK_DISPATCHED_ON_MAIN_THREAD,
                            WPARAM(self.validation_number),
                            LPARAM(0),
                        ) {
                            self.dispatcher.wake_posted.store(false, Ordering::Release);
                        };
                    }
                    break 'tasks;
                }
                let mut main_receiver = self.main_receiver.clone();
                match main_receiver.try_pop() {
                    Ok(Some(runnable)) => WindowsDispatcher::execute_runnable(runnable),
                    _ => break 'timeout_loop,
                }
            }

            // Someone could enqueue a Runnable here. The flag is still true, so they will not PostMessage.
            // We need to check for those Runnables after we clear the flag.
            self.dispatcher.wake_posted.store(false, Ordering::Release);
            let mut main_receiver = self.main_receiver.clone();
            match main_receiver.try_pop() {
                Ok(Some(runnable)) => {
                    self.dispatcher.wake_posted.store(true, Ordering::Release);

                    WindowsDispatcher::execute_runnable(runnable);
                }
                _ => break 'tasks,
            }
        }

        Some(0)
    }

    fn handle_dock_action_event(&self, action_idx: usize) -> Option<isize> {
        let Some(action) = self
            .state
            .jump_list
            .borrow()
            .dock_menus
            .get(action_idx)
            .map(|dock_menu| dock_menu.action.boxed_clone())
        else {
            log::error!("Dock menu for index {action_idx} not found");
            return Some(1);
        };
        self.with_callback(
            |callbacks| &callbacks.app_menu_action,
            |callback| callback(&*action),
        );
        Some(0)
    }

    fn handle_keyboard_layout_change(&self) -> Option<isize> {
        self.with_callback(
            |callbacks| &callbacks.keyboard_layout_change,
            |callback| callback(),
        );
        Some(0)
    }

    fn handle_power_broadcast(&self, wparam: WPARAM, lparam: LPARAM) -> Option<isize> {
        match wparam.0 as u32 {
            PBT_APMSUSPEND => {
                self.with_callback(|callbacks| &callbacks.system_sleep, |callback| callback());
            }
            PBT_APMRESUMEAUTOMATIC => {
                self.with_callback(|callbacks| &callbacks.system_wake, |callback| callback());
            }
            PBT_POWERSETTINGCHANGE => {
                if let Some(enabled) = unsafe { power_saving_status(lparam) } {
                    if self.state.low_power_mode_enabled.replace(enabled) != enabled {
                        self.with_callback(
                            |callbacks| &callbacks.low_power_mode_change,
                            |callback| callback(),
                        );
                    }
                }
            }
            _ => {}
        }
        Some(1)
    }

    #[cfg(feature = "d3d11")]
    fn handle_device_lost(&self, lparam: LPARAM) -> Option<isize> {
        let graphics = unsafe { (lparam.0 as *const GraphicsSession).as_ref()? };
        // A detached monitor can finish recovery after a new session has started.
        if !self
            .state
            .graphics
            .borrow()
            .as_ref()
            .is_some_and(|active| active.same_session(graphics))
        {
            return Some(0);
        }
        self.state.graphics.replace(Some(graphics.clone()));
        self.broadcast_recovery_message(WM_GPUI_GPU_DEVICE_LOST, lparam);
        Some(0)
    }

    #[cfg(feature = "d3d11")]
    fn broadcast_recovery_message(&self, message: u32, lparam: LPARAM) {
        let Some(windows) = self.raw_window_handles.upgrade() else {
            return;
        };
        // A recovery callback can re-enter teardown. Never hold the registry lock
        // while dispatching, or send to an HWND recycled since the snapshot.
        let windows: SmallVec<[_; 4]> = windows
            .read()
            .iter()
            .filter_map(|window| {
                let hwnd = window.as_raw();
                Some((hwnd, window_from_hwnd(hwnd)?))
            })
            .collect();
        for (hwnd, window) in windows {
            if !window.destroyed.get() {
                unsafe {
                    SendMessageW(
                        hwnd,
                        message,
                        Some(WPARAM(self.validation_number)),
                        Some(lparam),
                    )
                };
            }
        }
    }
}

unsafe fn power_saving_status(lparam: LPARAM) -> Option<bool> {
    let setting = unsafe { (lparam.0 as *const POWERBROADCAST_SETTING).as_ref()? };
    if setting.PowerSetting != GUID_POWER_SAVING_STATUS || setting.DataLength != 4 {
        return None;
    }
    let data = unsafe {
        std::ptr::addr_of!(setting.Data)
            .cast::<u32>()
            .read_unaligned()
    };
    match data {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

impl Drop for WindowsPlatform {
    fn drop(&mut self) {
        if let Some(stop) = self.vsync_stop.borrow_mut().take() {
            stop.store(true, Ordering::Release);
        }
        unsafe {
            if let Some(notification) = self.suspend_resume_notification.borrow_mut().take() {
                // SAFETY: notification was returned by RegisterSuspendResumeNotification.
                UnregisterSuspendResumeNotification(notification).log_err();
            }
            if let Some(notification) = self.power_saving_notification.borrow_mut().take() {
                UnregisterPowerSettingNotification(notification).log_err();
            }
            DestroyWindow(self.handle)
                .context("Destroying platform window")
                .log_err();
            OleUninitialize();
        }
    }
}

pub(crate) struct WindowCreationInfo {
    pub(crate) icon: HICON,
    pub(crate) executor: ForegroundExecutor,
    pub(crate) current_cursor: Option<HCURSOR>,
    pub(crate) cursor_visible: Arc<AtomicBool>,
    pub(crate) drop_target_helper: IDropTargetHelper,
    pub(crate) validation_number: usize,
    pub(crate) main_receiver: PriorityQueueReceiver<RunnableVariant>,
    pub(crate) platform_window_handle: HWND,
    pub(crate) platform: Weak<WindowsPlatformInner>,
    pub(crate) windows_build_number: u32,
    pub(crate) graphics: GraphicsSession,
    /// Shared with [`WindowsPlatformState::draw_coordinator`] and every other window.
    pub(crate) draw_coordinator: Rc<DrawCoordinator>,
}

struct PlatformWindowCreateContext {
    inner: Option<Result<Rc<WindowsPlatformInner>>>,
    raw_window_handles: std::sync::Weak<RwLock<SmallVec<[TrackedWindow; 4]>>>,
    validation_number: usize,
    main_sender: Option<PriorityQueueSender<RunnableVariant>>,
    main_receiver: Option<PriorityQueueReceiver<RunnableVariant>>,
    dispatcher: Option<Arc<WindowsDispatcher>>,
}

fn has_package_identity() -> bool {
    let mut package_full_name_length = 0;
    let result = unsafe {
        windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName(
            &mut package_full_name_length,
            None,
        )
    };
    if result == ERROR_INSUFFICIENT_BUFFER {
        true
    } else if result == APPMODEL_ERROR_NO_PACKAGE {
        false
    } else {
        log::warn!("failed to determine whether the process has package identity: {result:?}");
        false
    }
}

fn open_target(target: impl AsRef<OsStr>) -> Result<()> {
    let target = target.as_ref();
    let ret = unsafe {
        ShellExecuteW(
            None,
            windows::core::w!("open"),
            &HSTRING::from(target),
            None,
            None,
            SW_SHOWDEFAULT,
        )
    };
    if ret.0 as isize <= 32 {
        Err(anyhow::anyhow!(
            "Unable to open target: {}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

fn open_target_in_explorer(target: &Path) -> Result<()> {
    let dir = target.parent().context("No parent folder found")?;
    let desktop = unsafe { SHGetDesktopFolder()? };

    let mut dir_item = std::ptr::null_mut();
    unsafe {
        desktop.ParseDisplayName(
            HWND::default(),
            None,
            &HSTRING::from(dir),
            None,
            &mut dir_item,
            std::ptr::null_mut(),
        )?;
    }

    let mut file_item = std::ptr::null_mut();
    unsafe {
        desktop.ParseDisplayName(
            HWND::default(),
            None,
            &HSTRING::from(target),
            None,
            &mut file_item,
            std::ptr::null_mut(),
        )?;
    }

    let highlight = [file_item as *const _];
    unsafe { SHOpenFolderAndSelectItems(dir_item as _, Some(&highlight), 0) }.or_else(|err| {
        if err.code().0 == ERROR_FILE_NOT_FOUND.0 as i32 {
            // On some systems, the above call mysteriously fails with "file not
            // found" even though the file is there.  In these cases, ShellExecute()
            // seems to work as a fallback (although it won't select the file).
            open_target(dir).context("Opening target parent folder")
        } else {
            Err(anyhow::anyhow!("Can not open target path: {}", err))
        }
    })
}

fn file_open_dialog(
    options: PathPromptOptions,
    window: Option<HWND>,
) -> Result<Option<Vec<PathBuf>>> {
    let folder_dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL)? };

    let mut dialog_options = FOS_FILEMUSTEXIST;
    if options.multiple {
        dialog_options |= FOS_ALLOWMULTISELECT;
    }
    if options.directories {
        dialog_options |= FOS_PICKFOLDERS;
    }

    unsafe {
        folder_dialog.SetOptions(dialog_options)?;

        if let Some(prompt) = options.prompt {
            let prompt: &str = &prompt;
            folder_dialog.SetOkButtonLabel(&HSTRING::from(prompt))?;
        }

        if let Err(error) = folder_dialog.Show(window) {
            if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(error.into());
        }
    }

    let results = unsafe { folder_dialog.GetResults()? };
    let file_count = unsafe { results.GetCount()? };
    if file_count == 0 {
        return Ok(None);
    }

    let mut paths = Vec::with_capacity(file_count as usize);
    for i in 0..file_count {
        let item = unsafe { results.GetItemAt(i)? };
        let path = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH)?.to_string()? };
        paths.push(PathBuf::from(path));
    }

    Ok(Some(paths))
}

fn file_save_dialog(
    directory: PathBuf,
    suggested_name: Option<String>,
    window: Option<HWND>,
) -> Result<Option<PathBuf>> {
    let dialog: IFileSaveDialog = unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_ALL)? };
    if !directory.to_string_lossy().is_empty()
        && let Some(full_path) = directory
            .canonicalize()
            .context("failed to canonicalize directory")
            .log_err()
    {
        let full_path = dunce::simplified(&full_path);
        let full_path_string = full_path.display().to_string();
        let path_item: IShellItem =
            unsafe { SHCreateItemFromParsingName(&HSTRING::from(full_path_string), None)? };
        unsafe {
            dialog
                .SetFolder(&path_item)
                .context("failed to set dialog folder")
                .log_err()
        };
    }

    if let Some(suggested_name) = suggested_name {
        unsafe {
            dialog
                .SetFileName(&HSTRING::from(suggested_name))
                .context("failed to set file name")
                .log_err()
        };
    }

    unsafe {
        dialog.SetFileTypes(&[Common::COMDLG_FILTERSPEC {
            pszName: windows::core::w!("All files"),
            pszSpec: windows::core::w!("*.*"),
        }])?;
        if let Err(error) = dialog.Show(window) {
            if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(error.into());
        }
    }
    let shell_item = unsafe { dialog.GetResult()? };
    let file_path_string = unsafe {
        let pwstr = shell_item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let string = pwstr.to_string()?;
        CoTaskMemFree(Some(pwstr.0 as _));
        string
    };
    Ok(Some(PathBuf::from(file_path_string)))
}

fn load_icon() -> Result<HICON> {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    let module = unsafe { GetModuleHandleW(None).context("unable to get module handle")? };
    let handle = unsafe {
        LoadImageW(
            Some(module.into()),
            windows::core::PCWSTR(1 as _),
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        )
        .context("unable to load icon file")?
    };
    Ok(HICON(handle.0))
}

#[inline]
fn should_auto_hide_scrollbars() -> Result<bool> {
    let ui_settings = UISettings::new()?;
    Ok(ui_settings.AutoHideScrollBars()?)
}

/// Checks that this process can show windows in the session `environment` names.
fn check_can_show_windows(environment: &GraphicalEnvironment) -> Result<()> {
    let current = GraphicalEnvironment::detect().session_id;
    if let (Some(requested), Some(current)) = (environment.session_id, current)
        && requested != current
    {
        return Err(anyhow!(
            "windows can only be shown in this process's session ({current}), not session \
             {requested}"
        ));
    }
    if !is_window_station_visible() {
        return Err(anyhow!(
            "this process's window station is not interactive, so it can't show windows"
        ));
    }
    Ok(())
}

/// Whether this process's window station has a visible desktop. A service's, or an SSH login's,
/// doesn't.
fn is_window_station_visible() -> bool {
    use windows::Win32::System::StationsAndDesktops::{
        GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
    };

    let Ok(station) = (unsafe { GetProcessWindowStation() }) else {
        return false;
    };
    let mut flags = USEROBJECTFLAGS::default();
    // SAFETY: `flags` is valid for writes of the size passed.
    let result = unsafe {
        GetUserObjectInformationW(
            HANDLE(station.0),
            UOI_FLAGS,
            Some(&mut flags as *mut USEROBJECTFLAGS as *mut std::ffi::c_void),
            std::mem::size_of::<USEROBJECTFLAGS>() as u32,
            None,
        )
    };
    result.is_ok() && flags.dwFlags & WSF_VISIBLE as u32 != 0
}

const PLATFORM_WINDOW_CLASS_NAME: PCWSTR = w!("Zed::PlatformWindow");

fn register_platform_window_class() {
    let wc = WNDCLASSW {
        lpfnWndProc: Some(window_procedure),
        lpszClassName: PCWSTR(PLATFORM_WINDOW_CLASS_NAME.as_ptr()),
        ..Default::default()
    };
    unsafe { RegisterClassW(&wc) };
}

unsafe extern "system" fn window_procedure(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let params = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        let creation_context = params.lpCreateParams as *mut PlatformWindowCreateContext;
        let creation_context = unsafe { &mut *creation_context };

        let Some(main_sender) = creation_context.main_sender.take() else {
            creation_context.inner = Some(Err(anyhow!("missing main sender")));
            return LRESULT(0);
        };
        creation_context.dispatcher = Some(Arc::new(WindowsDispatcher::new(
            main_sender,
            hwnd,
            creation_context.validation_number,
        )));

        return match WindowsPlatformInner::new(creation_context) {
            Ok(inner) => {
                let weak = Box::new(Rc::downgrade(&inner));
                unsafe { set_window_long(hwnd, GWLP_USERDATA, Box::into_raw(weak) as isize) };
                creation_context.inner = Some(Ok(inner));
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            Err(error) => {
                creation_context.inner = Some(Err(error));
                LRESULT(0)
            }
        };
    }

    let ptr = unsafe { get_window_long(hwnd, GWLP_USERDATA) } as *mut Weak<WindowsPlatformInner>;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let inner = unsafe { &*ptr };
    let result = if let Some(inner) = inner.upgrade() {
        if cfg!(debug_assertions) {
            let inner = std::panic::AssertUnwindSafe(inner);
            match std::panic::catch_unwind(|| { inner }.handle_msg(hwnd, msg, wparam, lparam)) {
                Ok(result) => result,
                Err(_) => std::process::abort(),
            }
        } else {
            inner.handle_msg(hwnd, msg, wparam, lparam)
        }
    } else {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    };

    if msg == WM_NCDESTROY {
        unsafe { set_window_long(hwnd, GWLP_USERDATA, 0) };
        unsafe { drop(Box::from_raw(ptr)) };
    }

    result
}

const CREDENTIAL_CHUNK_SIZE: usize = 2048;
const CHUNKED_CREDENTIAL_PREFIX: &str = "zed:chunked:v1:";

fn parse_chunk_header(blob: &[u8]) -> Option<(usize, usize)> {
    let s = std::str::from_utf8(blob).ok()?;
    let rest = s.strip_prefix(CHUNKED_CREDENTIAL_PREFIX)?;
    // Format: "parts={parts}:len={len}"
    let mut parts = None;
    let mut len = None;
    for item in rest.split(':') {
        if let Some(p) = item.strip_prefix("parts=") {
            parts = p.parse::<usize>().ok();
        } else if let Some(l) = item.strip_prefix("len=") {
            len = l.parse::<usize>().ok();
        }
    }
    match (parts, len) {
        (Some(p), Some(l)) if p > 0 => Some((p, l)),
        _ => None,
    }
}

fn write_raw_credential(
    target_name: &str,
    username: &str,
    blob: &[u8],
    persist: CRED_PERSIST,
) -> Result<()> {
    if blob.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
        return Err(anyhow!(
            "credential blob of {} bytes exceeds Windows Credential Manager limit of {CRED_MAX_CREDENTIAL_BLOB_SIZE} bytes",
            blob.len()
        ));
    }
    let mut target_name_w: Vec<u16> = target_name.encode_utf16().chain(Some(0)).collect();
    let mut username_w: Vec<u16> = username.encode_utf16().chain(Some(0)).collect();
    let credentials = CREDENTIALW {
        LastWritten: unsafe { GetSystemTimeAsFileTime() },
        Flags: CRED_FLAGS(0),
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR::from_raw(target_name_w.as_mut_ptr()),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_ptr() as *mut _,
        Persist: persist,
        UserName: if username.is_empty() {
            PWSTR::null()
        } else {
            PWSTR::from_raw(username_w.as_mut_ptr())
        },
        ..CREDENTIALW::default()
    };
    unsafe {
        CredWriteW(&credentials, 0).map_err(|err| {
            anyhow!("Failed to write credentials to Windows Credential Manager for target '{target_name}': {err}")
        })?;
    }
    Ok(())
}

fn read_raw_credential(target_name: &str) -> Result<Option<(String, Vec<u8>)>> {
    let target_name_w: Vec<u16> = target_name.encode_utf16().chain(Some(0)).collect();
    let mut credentials: *mut CREDENTIALW = std::ptr::null_mut();
    let result = unsafe {
        CredReadW(
            PCWSTR::from_raw(target_name_w.as_ptr()),
            CRED_TYPE_GENERIC,
            None,
            &mut credentials,
        )
    };

    if let Err(err) = result {
        if err.code() == ERROR_NOT_FOUND.to_hresult() {
            return Ok(None);
        }
        return Err(err.into());
    }

    if credentials.is_null() {
        return Ok(None);
    }

    let result = unsafe { username_and_password(&*credentials) };
    unsafe { CredFree(credentials as *const _ as _) };
    result.map(Some)
}

fn delete_raw_credential(target_name: &str) -> Result<()> {
    let target_name_w: Vec<u16> = target_name.encode_utf16().chain(Some(0)).collect();
    let result = unsafe {
        CredDeleteW(
            PCWSTR::from_raw(target_name_w.as_ptr()),
            CRED_TYPE_GENERIC,
            None,
        )
    };
    if let Err(err) = result {
        if err.code() == ERROR_NOT_FOUND.to_hresult() {
            return Ok(());
        }
        return Err(err.into());
    }
    Ok(())
}

fn write_credentials_impl(
    url: &str,
    username: &str,
    password: &[u8],
    persist: CRED_PERSIST,
) -> Result<()> {
    let target_name = windows_credentials_target_name(url);

    // Clean up any previously stored chunks for this target
    if let Some((_, old_blob)) = read_raw_credential(&target_name)? {
        if let Some((old_parts, _)) = parse_chunk_header(&old_blob) {
            for i in 0..old_parts {
                let chunk_target = windows_credentials_chunk_target_name(url, i);
                let _ = delete_raw_credential(&chunk_target);
            }
        }
    }

    if password.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
        write_raw_credential(&target_name, username, password, persist)
    } else {
        let chunks: Vec<&[u8]> = password.chunks(CREDENTIAL_CHUNK_SIZE).collect();
        let part_count = chunks.len();

        for (i, chunk) in chunks.iter().enumerate() {
            let chunk_target = windows_credentials_chunk_target_name(url, i);
            write_raw_credential(&chunk_target, username, chunk, persist)?;
        }

        let header = format!(
            "{CHUNKED_CREDENTIAL_PREFIX}parts={part_count}:len={}",
            password.len()
        );
        write_raw_credential(&target_name, username, header.as_bytes(), persist)
    }
}

pub(crate) fn write_credentials_sync(url: &str, username: &str, password: &[u8]) -> Result<()> {
    write_credentials_impl(url, username, password, CRED_PERSIST_LOCAL_MACHINE)
}

pub(crate) fn read_credentials_sync(url: &str) -> Result<Option<(String, Vec<u8>)>> {
    let target_name = windows_credentials_target_name(url);
    let Some((username, blob)) = read_raw_credential(&target_name)? else {
        return Ok(None);
    };

    if let Some((parts, expected_len)) = parse_chunk_header(&blob) {
        let part_0_target = windows_credentials_chunk_target_name(url, 0);
        if let Some((_, first_chunk)) = read_raw_credential(&part_0_target)? {
            let mut combined = Vec::with_capacity(expected_len);
            combined.extend_from_slice(&first_chunk);
            for i in 1..parts {
                let chunk_target = windows_credentials_chunk_target_name(url, i);
                if let Some((_, chunk_blob)) = read_raw_credential(&chunk_target)? {
                    combined.extend_from_slice(&chunk_blob);
                } else {
                    return Err(anyhow!(
                        "Corrupted chunked credential for '{url}': part {i} of {parts} is missing"
                    ));
                }
            }
            if combined.len() != expected_len {
                return Err(anyhow!(
                    "Corrupted chunked credential for '{url}': expected length {expected_len}, got {}",
                    combined.len()
                ));
            }
            return Ok(Some((username, combined)));
        }
    }

    Ok(Some((username, blob)))
}

pub(crate) fn delete_credentials_sync(url: &str) -> Result<()> {
    let target_name = windows_credentials_target_name(url);
    if let Some((_, blob)) = read_raw_credential(&target_name)? {
        if let Some((parts, _)) = parse_chunk_header(&blob) {
            for i in 0..parts {
                let chunk_target = windows_credentials_chunk_target_name(url, i);
                let _ = delete_raw_credential(&chunk_target);
            }
        }
    }
    delete_raw_credential(&target_name)
}

/// Copies the username and secret out of a credential returned by `CredReadW`.
///
/// Both `UserName` and `CredentialBlob` are optional in Credential Manager and
/// come back as null pointers when absent, so they are treated as empty here.
///
/// # Safety
///
/// A non-null `UserName` must point to a NUL-terminated wide string and a
/// non-null `CredentialBlob` must be readable for `CredentialBlobSize` bytes,
/// as is the case for credentials returned by `CredReadW`.
unsafe fn username_and_password(credential: &CREDENTIALW) -> Result<(String, Vec<u8>)> {
    let username = if credential.UserName.is_null() {
        String::new()
    } else {
        // SAFETY: guaranteed by the caller.
        unsafe { credential.UserName.to_string()? }
    };
    let password = if credential.CredentialBlob.is_null() {
        Vec::new()
    } else {
        // SAFETY: guaranteed by the caller.
        unsafe {
            std::slice::from_raw_parts(
                credential.CredentialBlob,
                credential.CredentialBlobSize as usize,
            )
        }
        .to_vec()
    };
    Ok((username, password))
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};

    use crate::clipboard::read_raw_clipboard_text;
    use crate::{read_from_clipboard, write_to_clipboard};
    use gpui::ClipboardItem;
    use windows::Win32::Security::Credentials::{
        CRED_PERSIST_SESSION, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW,
        CredWriteW,
    };
    use windows::core::{PCWSTR, PWSTR};

    use super::{encode_restart_arguments, username_and_password};

    #[cfg(not(feature = "d3d11"))]
    #[test]
    fn test_platform_runs_headless_without_d3d11() -> anyhow::Result<()> {
        use std::{cell::RefCell, rc::Rc};

        use anyhow::Context as _;
        use gpui::{
            AppContext, Application, Empty, GraphicalEnvironment, WindowOptions, WindowingRequest,
        };
        use windows::Win32::UI::WindowsAndMessaging::PostQuitMessage;

        use super::{WINDOWING_REQUIRES_D3D11, WindowsPlatform};

        let error = WindowsPlatform::new(false)
            .err()
            .context("non-headless construction should fail without d3d11")?;
        assert_eq!(error.to_string(), WINDOWING_REQUIRES_D3D11);
        let platform = Rc::new(WindowsPlatform::new(true)?);
        let environment = GraphicalEnvironment::detect();
        let outcome = Rc::new(RefCell::new(None));
        Application::with_platform(platform).run({
            let outcome = outcome.clone();
            move |cx| {
                let headless = cx.graphical_environment().is_none();
                let windowing = cx.request_windowing(WindowingRequest::Windowed(environment));
                let window = cx.open_window(WindowOptions::default(), |_, cx| cx.new(|_| Empty));
                cx.foreground_executor()
                    .spawn(async move {
                        let windowing = windowing.await;
                        let window = window.await;
                        *outcome.borrow_mut() = Some((headless, windowing, window));
                        unsafe { PostQuitMessage(0) };
                    })
                    .detach();
            }
        });

        let (headless, windowing, window) = outcome.take().context("launch task did not run")?;
        assert!(headless);
        assert_eq!(
            windowing.expect_err("windowing should fail").to_string(),
            "a platform created headless can't switch windowing modes",
        );
        assert_eq!(
            window
                .expect_err("opening a window should fail")
                .to_string(),
            "cannot open windows while headless",
        );
        Ok(())
    }

    #[test]
    fn test_read_credential_with_username() {
        assert_eq!(
            round_trip_credential(Some("alice"), b"secret"),
            ("alice".to_string(), b"secret".to_vec())
        );
    }

    #[test]
    fn test_read_credential_without_username() {
        assert_eq!(
            round_trip_credential(None, b"secret"),
            (String::new(), b"secret".to_vec())
        );
    }

    fn round_trip_credential(username: Option<&str>, secret: &[u8]) -> (String, Vec<u8>) {
        let mut target_name: Vec<u16> = format!(
            "zed-test-{}-{}",
            std::process::id(),
            username.unwrap_or_default()
        )
        .encode_utf16()
        .chain(Some(0))
        .collect();
        let mut username: Vec<u16> = username
            .map(|username| username.encode_utf16().chain(Some(0)).collect())
            .unwrap_or_default();
        let mut secret = secret.to_vec();
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR::from_raw(target_name.as_mut_ptr()),
            CredentialBlobSize: secret.len() as u32,
            CredentialBlob: secret.as_mut_ptr(),
            Persist: CRED_PERSIST_SESSION,
            UserName: if username.is_empty() {
                PWSTR::null()
            } else {
                PWSTR::from_raw(username.as_mut_ptr())
            },
            ..CREDENTIALW::default()
        };
        let target_name = PCWSTR::from_raw(target_name.as_ptr());
        unsafe { CredWriteW(&credential, 0) }.unwrap();

        let mut credentials: *mut CREDENTIALW = std::ptr::null_mut();
        unsafe { CredReadW(target_name, CRED_TYPE_GENERIC, None, &mut credentials) }.unwrap();
        let result = unsafe { username_and_password(&*credentials) };
        unsafe { CredFree(credentials as *const _ as _) };
        unsafe { CredDeleteW(target_name, CRED_TYPE_GENERIC, None) }.unwrap();
        result.unwrap()
    }

    #[test]
    fn test_encode_restart_arguments() {
        assert_eq!(encode_restart_arguments(&[]), OsStr::new(""));
        assert_eq!(
            encode_restart_arguments(&[
                OsString::from("--user-data-dir"),
                OsString::from(r"C:\Zed Data"),
            ]),
            OsStr::new(r#""--user-data-dir" "C:\Zed Data""#)
        );
        assert_eq!(
            encode_restart_arguments(&[OsString::from(r"C:\")]),
            OsStr::new(r#""C:\\""#)
        );
    }

    #[test]
    fn test_clipboard() {
        let item = ClipboardItem::new_string("你好，我是张小白".to_string());
        write_to_clipboard(item.clone());
        assert_eq!(read_from_clipboard(), Some(item));

        let item = ClipboardItem::new_string("12345".to_string());
        write_to_clipboard(item.clone());
        assert_eq!(read_from_clipboard(), Some(item));

        let item = ClipboardItem::new_string_with_json_metadata("abcdef".to_string(), vec![3, 4]);
        write_to_clipboard(item.clone());
        assert_eq!(read_from_clipboard(), Some(item));

        let item =
            ClipboardItem::new_string_with_json_metadata("before\0after".to_string(), vec![12]);
        write_to_clipboard(item);
        assert_eq!(
            read_from_clipboard(),
            Some(ClipboardItem::new_string_with_json_metadata(
                "before after".to_string(),
                vec![12],
            )),
        );

        let item = ClipboardItem::new_string_with_json_metadata("a\nb\nc".to_string(), vec![5]);
        write_to_clipboard(item.clone());
        assert_eq!(read_raw_clipboard_text().as_deref(), Some("a\r\nb\r\nc"));
        assert_eq!(read_from_clipboard(), Some(item));

        let item =
            ClipboardItem::new_string_with_json_metadata("a\r\nb\nc\rd".to_string(), vec![6]);
        write_to_clipboard(item);
        assert_eq!(read_raw_clipboard_text().as_deref(), Some("a\r\nb\r\nc\rd"));
        assert_eq!(
            read_from_clipboard(),
            Some(ClipboardItem::new_string_with_json_metadata(
                "a\nb\nc\rd".to_string(),
                vec![6],
            )),
        );
    }

    #[test]
    fn test_parse_chunk_header() {
        use super::parse_chunk_header;

        assert_eq!(parse_chunk_header(b""), None);
        assert_eq!(parse_chunk_header(b"hello world"), None);
        assert_eq!(parse_chunk_header(b"zed:chunked:v1:"), None);
        assert_eq!(parse_chunk_header(b"zed:chunked:v1:parts=0:len=0"), None);
        assert_eq!(
            parse_chunk_header(b"zed:chunked:v1:parts=3:len=5120"),
            Some((3, 5120))
        );
        assert_eq!(
            parse_chunk_header(b"zed:chunked:v1:parts=10:len=20000"),
            Some((10, 20000))
        );
    }

    #[test]
    fn test_chunked_credentials_round_trip() {
        use super::{
            delete_credentials_sync, read_credentials_sync, read_raw_credential,
            write_credentials_impl,
        };
        use crate::windows_credentials_chunk_target_name;

        let test_url = format!("zed-test-url-chunked-{}", std::process::id());
        let username = "test_oauth_user";
        // 5500 bytes easily exceeds the 2560-byte Windows limit and requires 3 chunks (2048 + 2048 + 1404)
        let large_token: Vec<u8> = (0..5500).map(|i| (i % 251) as u8).collect();

        // Write chunked credential using session persistence
        write_credentials_impl(
            &test_url,
            username,
            &large_token,
            CRED_PERSIST_SESSION,
        )
        .unwrap();

        // Check that chunks were created
        assert!(read_raw_credential(&windows_credentials_chunk_target_name(&test_url, 0)).unwrap().is_some());
        assert!(read_raw_credential(&windows_credentials_chunk_target_name(&test_url, 1)).unwrap().is_some());
        assert!(read_raw_credential(&windows_credentials_chunk_target_name(&test_url, 2)).unwrap().is_some());

        // Read and verify round-trip reassembly
        let retrieved = read_credentials_sync(&test_url).unwrap();
        assert!(retrieved.is_some());
        let (retrieved_user, retrieved_token) = retrieved.unwrap();
        assert_eq!(retrieved_user, username);
        assert_eq!(retrieved_token.len(), large_token.len());
        assert_eq!(retrieved_token, large_token);

        // Delete and verify all parts and header are cleaned up
        delete_credentials_sync(&test_url).unwrap();
        assert!(read_credentials_sync(&test_url).unwrap().is_none());
        assert!(read_raw_credential(&windows_credentials_chunk_target_name(&test_url, 0)).unwrap().is_none());
        assert!(read_raw_credential(&windows_credentials_chunk_target_name(&test_url, 1)).unwrap().is_none());
        assert!(read_raw_credential(&windows_credentials_chunk_target_name(&test_url, 2)).unwrap().is_none());
    }

    #[test]
    fn test_chunked_credentials_shrink_cleanup() {
        use super::{
            delete_credentials_sync, read_credentials_sync, read_raw_credential,
            write_credentials_impl,
        };
        use crate::windows_credentials_chunk_target_name;

        let test_url = format!("zed-test-url-shrink-{}", std::process::id());
        let username = "test_shrink_user";
        // 5000 bytes (3 chunks)
        let large_token: Vec<u8> = (0..5000).map(|i| (i % 251) as u8).collect();

        write_credentials_impl(
            &test_url,
            username,
            &large_token,
            CRED_PERSIST_SESSION,
        )
        .unwrap();

        assert!(read_raw_credential(&windows_credentials_chunk_target_name(&test_url, 0)).unwrap().is_some());
        assert!(read_raw_credential(&windows_credentials_chunk_target_name(&test_url, 1)).unwrap().is_some());
        assert!(read_raw_credential(&windows_credentials_chunk_target_name(&test_url, 2)).unwrap().is_some());

        // Overwrite with a small credential (100 bytes)
        let small_secret = b"small_secret_token";
        write_credentials_impl(
            &test_url,
            username,
            small_secret,
            CRED_PERSIST_SESSION,
        )
        .unwrap();

        // Old chunk parts should have been deleted!
        assert!(read_raw_credential(&windows_credentials_chunk_target_name(&test_url, 0)).unwrap().is_none());
        assert!(read_raw_credential(&windows_credentials_chunk_target_name(&test_url, 1)).unwrap().is_none());
        assert!(read_raw_credential(&windows_credentials_chunk_target_name(&test_url, 2)).unwrap().is_none());

        // Read credential returns the new small secret
        let (user, secret) = read_credentials_sync(&test_url).unwrap().unwrap();
        assert_eq!(user, username);
        assert_eq!(secret, small_secret);

        delete_credentials_sync(&test_url).unwrap();
    }
}
