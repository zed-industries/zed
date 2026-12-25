use std::{ffi::OsString, mem::DropGuard, path::PathBuf, thread};

use anyhow::{Context as _, Result};
use windows::{
    Win32::{
        Foundation::*,
        System::LibraryLoader::*,
        UI::{Controls::*, WindowsAndMessaging::*},
    },
    core::{HSTRING, PCWSTR, w},
};

use crate::updater::{JOBS, perform_update};

const PROGRESS_BAR: i32 = 100;
const WM_JOB_UPDATED: u32 = WM_APP + 1;
const WM_FINISHED: u32 = WM_APP + 2;

pub(crate) fn run(app_dir: PathBuf, launch: bool, launch_arguments: Vec<OsString>) -> Result<()> {
    let mut worker = None;
    show_dialog(|hwnd| {
        let handle = hwnd.0 as isize;
        let result = thread::Builder::new().spawn(move || {
            let hwnd = HWND(handle as _);
            let _close = DropGuard::new(hwnd, |hwnd| unsafe {
                SendMessageW(hwnd, WM_FINISHED, None, None);
            });
            perform_update(&app_dir, launch, &launch_arguments, || {
                if let Err(error) =
                    unsafe { PostMessageW(Some(hwnd), WM_JOB_UPDATED, WPARAM(0), LPARAM(0)) }
                {
                    log::warn!("Failed to report update progress: {error}");
                }
            })
        });
        if result.is_err() {
            finish_dialog(hwnd);
        }
        worker = Some(result);
    })?;
    let worker = worker.context("Update dialog did not initialize")??;
    worker
        .join()
        .map_err(|_| anyhow::anyhow!("Update worker panicked"))?
}

fn show_dialog<F: FnOnce(HWND)>(on_init: F) -> Result<()> {
    let controls = INITCOMMONCONTROLSEX {
        dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_PROGRESS_CLASS,
    };
    unsafe { InitCommonControlsEx(&controls) }.ok()?;
    let module = unsafe { GetModuleHandleW(None) }?;

    // DialogBoxParamW passes on_init synchronously to WM_INITDIALOG and never retains it.
    let mut on_init = Some(on_init);
    let result = unsafe {
        DialogBoxParamW(
            Some(module.into()),
            w!("ZED_UPDATE"),
            None,
            Some(dialog_proc::<F>),
            LPARAM(std::ptr::from_mut(&mut on_init) as isize),
        )
    };
    if result == -1 {
        return Err(windows::core::Error::from_thread()).context("Creating update dialog");
    }
    Ok(())
}

fn finish_dialog(hwnd: HWND) {
    if let Err(error) = unsafe { EndDialog(hwnd, 0) } {
        log::error!("Failed to close update dialog: {error}");
    }
}

unsafe extern "system" fn dialog_proc<F: FnOnce(HWND)>(
    hwnd: HWND,
    message: u32,
    _wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    match message {
        WM_INITDIALOG => unsafe {
            if let Ok(icon) = GetModuleHandleW(None)
                .and_then(|module| LoadIconW(Some(module.into()), PCWSTR(1 as _)))
            {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_BIG as _)),
                    Some(LPARAM(icon.0 as _)),
                );
            }
            SendDlgItemMessageW(
                hwnd,
                PROGRESS_BAR,
                PBM_SETRANGE32,
                WPARAM(0),
                LPARAM(JOBS.len() as _),
            );
            SendDlgItemMessageW(hwnd, PROGRESS_BAR, PBM_SETSTEP, WPARAM(1), LPARAM(0));
            let on_init = &mut *(lparam.0 as *mut Option<F>);
            if let Some(start) = on_init.take() {
                start(hwnd);
            }
        },
        WM_JOB_UPDATED => unsafe {
            SendDlgItemMessageW(hwnd, PROGRESS_BAR, PBM_STEPIT, WPARAM(0), LPARAM(0));
        },
        WM_FINISHED => finish_dialog(hwnd),
        // A file swap cannot be cancelled, including via Escape or Enter.
        WM_CLOSE | WM_COMMAND => {}
        _ => return 0,
    }
    1
}

pub(crate) fn show_error(content: String) {
    show_message("Error: Zed update failed.", content, MB_ICONERROR);
}

pub(crate) fn show_warning(title: &str, content: String) {
    show_message(title, content, MB_ICONWARNING);
}

fn show_message(title: &str, mut content: String, icon: MESSAGEBOX_STYLE) {
    if content.len() > 600 {
        content.truncate(content.floor_char_boundary(600));
        content.push_str("...");
    }
    let result = unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(content),
            &HSTRING::from(title),
            icon | MB_SYSTEMMODAL,
        )
    };
    if result.0 == 0 {
        log::error!(
            "Failed to show update message: {}",
            windows::core::Error::from_thread()
        );
    }
}
