#![cfg(target_os = "windows")]

use std::{
    ffi::{OsString, c_void},
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    process::Command,
};

use windows::{
    Win32::{
        Foundation::*,
        System::{Com::*, LibraryLoader::*},
        UI::Shell::*,
    },
    core::*,
};

cfg_select! {
    feature = "stable" => {
        const CLASS_ID: GUID = GUID::from_u128(0x6a1f6b13_3b82_48a1_9e06_7bb0a6d0bffd);
        const CONTEXT_MENU_KEY: &str = r"Software\Classes\ZedContextMenu";
    }
    feature = "preview" => {
        const CLASS_ID: GUID = GUID::from_u128(0xaf8e85ea_fb20_4db2_93cf_56513c1ec697);
        const CONTEXT_MENU_KEY: &str = r"Software\Classes\ZedPreviewContextMenu";
    }
    feature = "nightly" => {
        const CLASS_ID: GUID = GUID::from_u128(0x266f2cfe_1653_42af_b55c_fe3590c83871);
        const CONTEXT_MENU_KEY: &str = r"Software\Classes\ZedNightlyContextMenu";
    }
    _ => {
        const CLASS_ID: GUID = GUID::from_u128(0x685f4d49_6718_4c55_b271_ebb5c6a48d6f);
        const CONTEXT_MENU_KEY: &str = r"Software\Classes\ZedDevContextMenu";
    }
}

#[implement(IExplorerCommand)]
struct ExplorerCommand;

#[allow(non_snake_case)]
impl IExplorerCommand_Impl for ExplorerCommand_Impl {
    fn GetTitle(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        let title = windows_registry::CURRENT_USER
            .open(CONTEXT_MENU_KEY)
            .and_then(|key| key.get_hstring("Title"))
            .unwrap_or_else(|_| HSTRING::from("Open with Zed"));
        unsafe { SHStrDupW(&title) }
    }

    fn GetIcon(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        let executable = zed_exe_path()?;
        unsafe { SHStrDupW(&HSTRING::from(executable.as_path())) }
    }

    fn GetToolTip(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(GUID::zeroed())
    }

    fn GetState(&self, _: Ref<IShellItemArray>, _: BOOL) -> Result<u32> {
        Ok(ECS_ENABLED.0 as _)
    }

    fn Invoke(&self, items: Ref<IShellItemArray>, _: Ref<IBindCtx>) -> Result<()> {
        let items = items.ok()?;
        let count = unsafe { items.GetCount()? };
        let mut paths = Vec::with_capacity(count as usize);
        let mut first_error = None;
        for index in 0..count {
            let name = unsafe {
                items
                    .GetItemAt(index)
                    .and_then(|item| item.GetDisplayName(SIGDN_FILESYSPATH))
            };
            let name = match name {
                Ok(name) => name,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            paths.push(unsafe { OsString::from_wide(name.as_wide()) });
            unsafe { CoTaskMemFree(Some(name.as_ptr().cast())) };
        }

        // Virtual shell items shouldn't prevent opening the files selected alongside them.
        if paths.is_empty() {
            return match first_error {
                Some(error) => Err(error),
                None => Ok(()),
            };
        }
        open_paths(&zed_exe_path()?, &paths)
    }

    fn GetFlags(&self) -> Result<u32> {
        Ok(ECF_DEFAULT.0 as _)
    }

    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        Err(E_NOTIMPL.into())
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "Explorer invokes this command synchronously"
)]
fn open_paths(executable: &Path, paths: &[OsString]) -> Result<()> {
    let Err(error) = Command::new(executable).args(paths).spawn() else {
        return Ok(());
    };

    // Let CreateProcessW enforce the command-line limit after Rust quotes the paths.
    if paths.len() == 1 || error.raw_os_error() != Some(ERROR_FILENAME_EXCED_RANGE.0 as i32) {
        return Err(error.into());
    }
    let (first, second) = paths.split_at(paths.len() / 2);
    open_paths(executable, first)?;
    open_paths(executable, second)
}

#[implement(IClassFactory)]
struct ExplorerCommandFactory;

impl IClassFactory_Impl for ExplorerCommandFactory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        if out.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *out = std::ptr::null_mut() };
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }

        let command: IExplorerCommand = ExplorerCommand.into();
        unsafe { command.query(iid, out).ok() }
    }

    fn LockServer(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
}

#[unsafe(no_mangle)]
extern "system" fn DllGetClassObject(
    class_id: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || class_id.is_null() || iid.is_null() {
        return E_INVALIDARG;
    }

    unsafe { *out = std::ptr::null_mut() };
    if unsafe { *class_id } != CLASS_ID {
        return CLASS_E_CLASSNOTAVAILABLE;
    }

    let factory: IClassFactory = ExplorerCommandFactory.into();
    unsafe { factory.query(iid, out) }
}

fn zed_exe_path() -> Result<PathBuf> {
    // The DLL lives in Zed's appx directory, but the process hosting it belongs to Windows.
    let mut module = HMODULE::default();
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(DllGetClassObject as *const u16),
            &mut module,
        )?;
    }

    let mut buffer = vec![0u16; MAX_PATH as usize];
    loop {
        let length = unsafe { GetModuleFileNameW(Some(module), &mut buffer) } as usize;
        if length == 0 {
            return Err(Error::from_thread());
        }
        if length < buffer.len() {
            let path = PathBuf::from(OsString::from_wide(&buffer[..length]));
            let directory = path.parent().and_then(Path::parent).ok_or(E_FAIL)?;
            return Ok(directory.join("Zed.exe"));
        }
        buffer.resize(buffer.len() * 2, 0);
    }
}
