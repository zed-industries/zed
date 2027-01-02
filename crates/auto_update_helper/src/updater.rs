use std::{
    ffi::{OsStr, OsString},
    fs, io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result};
use windows::{
    Win32::{
        Foundation::ERROR_MORE_DATA,
        System::RestartManager::{
            CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmGetList, RmRegisterResources,
            RmShutdown, RmStartSession,
        },
    },
    core::{PCWSTR, PWSTR},
};

#[derive(Debug)]
pub(crate) enum Job {
    CreateDir(&'static str),
    CreateDirIfStaged(&'static str),
    Move(&'static str, &'static str),
    MoveIfExists(&'static str, &'static str),
}

pub(crate) const JOBS: &[Job] = &[
    Job::CreateDir("old"),
    Job::Move("Zed.exe", r"old\Zed.exe"),
    Job::CreateDir(r"old\bin"),
    Job::Move(r"bin\Zed.exe", r"old\bin\Zed.exe"),
    Job::Move(r"bin\zed", r"old\bin\zed"),
    // ConPTY prefers a legacy host next to conpty.dll over the architecture-specific one.
    Job::MoveIfExists("OpenConsole.exe", r"old\OpenConsole.exe"),
    Job::CreateDir(r"old\x64"),
    Job::CreateDir(r"old\arm64"),
    Job::MoveIfExists(r"x64\OpenConsole.exe", r"old\x64\OpenConsole.exe"),
    Job::MoveIfExists(r"arm64\OpenConsole.exe", r"old\arm64\OpenConsole.exe"),
    Job::Move("conpty.dll", r"old\conpty.dll"),
    Job::Move(r"install\Zed.exe", "Zed.exe"),
    Job::Move(r"install\bin\Zed.exe", r"bin\Zed.exe"),
    Job::Move(r"install\bin\zed", r"bin\zed"),
    Job::CreateDirIfStaged("x64"),
    Job::CreateDirIfStaged("arm64"),
    Job::MoveIfExists(r"install\x64\OpenConsole.exe", r"x64\OpenConsole.exe"),
    Job::MoveIfExists(r"install\arm64\OpenConsole.exe", r"arm64\OpenConsole.exe"),
    Job::Move(r"install\conpty.dll", "conpty.dll"),
];

impl Job {
    // Only roll back changes we made. Pre-existing directories must still be
    // there when the original console hosts are moved back into them.
    fn apply(&self, app_dir: &Path) -> io::Result<bool> {
        match self {
            Self::CreateDirIfStaged(name)
                if !app_dir.join("install").join(name).try_exists()? =>
            {
                return Ok(false);
            }
            Self::CreateDir(name) | Self::CreateDirIfStaged(name) => {
                let directory = app_dir.join(name);
                if directory.is_dir() {
                    return Ok(false);
                }
                fs::create_dir(directory)?;
            }
            Self::MoveIfExists(from, _) if !app_dir.join(from).try_exists()? => return Ok(false),
            Self::Move(from, to) | Self::MoveIfExists(from, to) => {
                fs::rename(app_dir.join(from), app_dir.join(to))?;
            }
        }
        Ok(true)
    }

    fn rollback(&self, app_dir: &Path) -> io::Result<()> {
        match self {
            Self::CreateDir(name) | Self::CreateDirIfStaged(name) => {
                fs::remove_dir(app_dir.join(name))
            }
            Self::Move(from, to) | Self::MoveIfExists(from, to) => {
                fs::rename(app_dir.join(to), app_dir.join(from))
            }
        }
    }

    fn apply_with_retry(&self, app_dir: &Path) -> io::Result<bool> {
        let start = Instant::now();
        loop {
            match self.apply(app_dir) {
                Err(error)
                    if error.kind() != io::ErrorKind::NotFound
                        && start.elapsed() < Duration::from_secs(3) =>
                {
                    log::warn!("{self:?} failed, retrying: {error}");
                    std::thread::sleep(Duration::from_millis(50));
                }
                result => return result,
            }
        }
    }
}

fn replace_files(app_dir: &Path, mut on_progress: impl FnMut()) -> Result<()> {
    let mut applied = Vec::new();
    for job in JOBS {
        log::info!("Applying {job:?}");
        match job.apply_with_retry(app_dir) {
            Ok(true) => applied.push(job),
            Ok(false) => {}
            Err(error) => {
                let mut rollback_failed = false;
                for previous in applied.into_iter().rev() {
                    if let Err(rollback_error) = previous.rollback(app_dir) {
                        log::error!("Failed to roll back {previous:?}: {rollback_error}");
                        rollback_failed = true;
                    }
                }
                let status = if rollback_failed {
                    "rollback incomplete"
                } else {
                    "no changes retained"
                };
                return Err(error).with_context(|| format!("Update failed at {job:?}, {status}"));
            }
        }
        on_progress();
    }

    // Only delete the backups once every replacement succeeded.
    for name in ["updates", "install", "old"] {
        let directory = app_dir.join(name);
        if let Err(error) = fs::remove_dir_all(&directory)
            && error.kind() != io::ErrorKind::NotFound
        {
            log::warn!("Failed to remove {}: {error}", directory.display());
        }
    }
    Ok(())
}

/// A Windows Restart Manager session. Ends the session on drop so all error paths clean up.
struct RmSession {
    handle: u32,
}

impl RmSession {
    fn new() -> Result<Self> {
        let mut handle = 0;
        let mut session_key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
        unsafe { RmStartSession(&mut handle, None, PWSTR::from_raw(session_key.as_mut_ptr())) }
            .ok()
            .context("RmStartSession failed")?;
        Ok(Self { handle })
    }

    fn register_files(&self, paths: &[PathBuf]) -> Result<()> {
        let wide_paths: Vec<Vec<u16>> = paths
            .iter()
            .map(|path| {
                OsStr::new(path.as_os_str())
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect()
            })
            .collect();
        let pcwstrs: Vec<PCWSTR> = wide_paths
            .iter()
            .map(|path| PCWSTR::from_raw(path.as_ptr()))
            .collect();
        unsafe { RmRegisterResources(self.handle, Some(&pcwstrs), None, None) }
            .ok()
            .context("RmRegisterResources failed")
    }

    fn holders(&self) -> Result<Vec<LockHolder>> {
        let mut needed = 0;
        let mut count = 0;
        let mut reboot_reasons = 0;
        let result = unsafe {
            RmGetList(
                self.handle,
                &mut needed,
                &mut count,
                None,
                &mut reboot_reasons,
            )
        };
        if result.is_err() && result != ERROR_MORE_DATA {
            anyhow::bail!("RmGetList failed: {result:?}");
        }
        if needed == 0 {
            return Ok(Vec::new());
        }

        let mut infos = vec![RM_PROCESS_INFO::default(); needed as usize];
        loop {
            let mut written = infos.len() as u32;
            let result = unsafe {
                RmGetList(
                    self.handle,
                    &mut needed,
                    &mut written,
                    Some(infos.as_mut_ptr()),
                    &mut reboot_reasons,
                )
            };
            if result.is_ok() {
                return Ok(infos
                    .iter()
                    .take(written as usize)
                    .map(|info| LockHolder {
                        pid: info.Process.dwProcessId,
                        name: wide_string(&info.strAppName),
                    })
                    .collect());
            }
            if result != ERROR_MORE_DATA || needed <= written {
                anyhow::bail!("RmGetList failed: {result:?}");
            }
            infos.resize(needed as usize, RM_PROCESS_INFO::default());
        }
    }

    fn shutdown(&self) -> Result<()> {
        unsafe { RmShutdown(self.handle, 0, None) }
            .ok()
            .context("RmShutdown failed")
    }
}

impl Drop for RmSession {
    fn drop(&mut self) {
        let error = unsafe { RmEndSession(self.handle) };
        if error.is_err() {
            log::warn!("RmEndSession failed: {error:?}");
        }
    }
}

#[derive(Debug)]
struct LockHolder {
    pid: u32,
    name: String,
}

impl std::fmt::Display for LockHolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (pid {})", self.name, self.pid)
    }
}

fn wide_string(buffer: &[u16]) -> String {
    let len = buffer
        .iter()
        .position(|character| *character == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

/// Attempts to use Windows Restart Manager to release file handles held by other processes
/// (e.g., Explorer.exe) on the files we need to move during the update. This is best-effort:
/// the updater still retries moves if this fails.
fn release_file_handles(app_dir: &Path) -> Result<()> {
    let files_to_release: Vec<PathBuf> = ["Zed.exe", "bin\\Zed.exe", "bin\\zed", "conpty.dll"]
        .iter()
        .map(|name| app_dir.join(name))
        .filter(|path| path.exists())
        .collect();
    if files_to_release.is_empty() {
        return Ok(());
    }

    log::info!("Attempting to release file handles using Restart Manager...");
    let session = RmSession::new()?;
    session.register_files(&files_to_release)?;
    let holders = session.holders()?;
    if holders.is_empty() {
        log::info!("No processes are holding handles to the files");
        return Ok(());
    }

    log::info!(
        "{} process(es) are holding handles to the files, requesting release: {}",
        holders.len(),
        holders
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    session.shutdown()?;
    log::info!("Successfully requested handle release");
    Ok(())
}

/// The `old\\` paths that the swap renames onto. Leftovers are cleaned up or moved aside before
/// any current installation files are touched.
const OLD_DESTINATIONS: &[&str] = &[
    "Zed.exe",
    "bin\\Zed.exe",
    "bin\\zed",
    "OpenConsole.exe",
    "x64\\OpenConsole.exe",
    "arm64\\OpenConsole.exe",
    "conpty.dll",
];

const STALE_DIR: &str = "old\\stale";
const DEFERRALS_FILE: &str = "tools\\auto_update_helper.deferrals";
pub(crate) const DEFERRAL_NOTICE_THRESHOLD: u32 = 3;

/// Delete stale files that have become available. Still-locked entries stay in place; they are
/// never used as destinations by later swaps.
fn remove_released_stale_files(stale_dir: &Path) {
    let Ok(entries) = fs::read_dir(stale_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match fs::remove_file(&path) {
            Ok(()) => log::info!("Removed stale file {}", path.display()),
            Err(error) => log::info!("Stale file {} is still in use: {error}", path.display()),
        }
    }
    if let Err(error) = fs::remove_dir(stale_dir)
        && error.kind() != io::ErrorKind::NotFound
        && error.kind() != io::ErrorKind::DirectoryNotEmpty
    {
        log::debug!(
            "Could not remove stale directory {}: {error}",
            stale_dir.display()
        );
    }
}

fn holders_for(path: &Path) -> Vec<LockHolder> {
    let result = (|| {
        let session = RmSession::new()?;
        session.register_files(&[path.to_path_buf()])?;
        session.holders()
    })();
    match result {
        Ok(holders) => holders,
        Err(error) => {
            log::warn!(
                "Could not identify processes holding {}: {error:#}",
                path.display()
            );
            Vec::new()
        }
    }
}

/// Removes or moves aside old destination files before the swap. A running image cannot be
/// deleted or replaced, but Windows permits renaming it; moving it to a unique stale path avoids
/// killing a CLI or another Zed instance that may still be using it. If even the rename is
/// denied (for example, the file was opened without FILE_SHARE_DELETE), defer the update.
fn clear_old_destinations(app_dir: &Path) -> Result<()> {
    let old_dir = app_dir.join("old");
    let stale_dir = app_dir.join(STALE_DIR);
    remove_released_stale_files(&stale_dir);
    let run_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut blocked = Vec::new();

    for name in OLD_DESTINATIONS {
        let path = old_dir.join(name);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                blocked.push((path, error.to_string()));
                continue;
            }
            Ok(_) => {}
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                log::info!("Removed leftover {}", path.display());
                continue;
            }
            Err(remove_error) => {
                let stale_path = stale_dir.join(format!("{run_id}-{}", name.replace('\\', "-")));
                match fs::create_dir_all(&stale_dir).and_then(|()| fs::rename(&path, &stale_path)) {
                    Ok(()) => log::info!(
                        "Moved leftover {} aside to {} (could not delete it: {remove_error})",
                        path.display(),
                        stale_path.display()
                    ),
                    Err(rename_error) => {
                        log::error!(
                            "Could not clear leftover {}: delete failed ({remove_error}); move failed ({rename_error})",
                            path.display()
                        );
                        blocked.push((
                            path,
                            format!("{remove_error}; rename failed: {rename_error}"),
                        ));
                    }
                }
            }
        }
    }

    if blocked.is_empty() {
        return Ok(());
    }
    let reasons = blocked
        .iter()
        .map(|(path, error)| {
            let holders = holders_for(path);
            let holder_names = holders.iter().map(ToString::to_string).collect::<Vec<_>>();
            if holder_names.is_empty() {
                format!("{} ({error})", path.display())
            } else {
                format!(
                    "{} ({error}; held by {})",
                    path.display(),
                    holder_names.join(", ")
                )
            }
        })
        .collect::<Vec<_>>();
    anyhow::bail!(
        "leftover files from a previous update cannot be moved aside: {}",
        reasons.join("; ")
    )
}

fn record_deferral(app_dir: &Path) -> u32 {
    let path = app_dir.join(DEFERRALS_FILE);
    let attempts = fs::read_to_string(&path)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0)
        .saturating_add(1);
    if let Some(parent) = path.parent()
        && let Err(error) = fs::create_dir_all(parent)
    {
        log::warn!("Could not create {}: {error}", parent.display());
    }
    if let Err(error) = fs::write(&path, attempts.to_string()) {
        log::warn!(
            "Could not record update deferral in {}: {error}",
            path.display()
        );
    }
    attempts
}

#[derive(Debug)]
pub(crate) struct UpdateDeferred {
    pub(crate) reason: anyhow::Error,
    pub(crate) attempts: u32,
}

impl std::fmt::Display for UpdateDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "The update was postponed (attempt {}) and will be retried the next time Zed exits. Restarting Windows may release the files.",
            self.attempts
        )
    }
}

impl std::error::Error for UpdateDeferred {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.reason.as_ref())
    }
}

#[allow(clippy::disallowed_methods, reason = "doesn't run in the main binary")]
fn zed_launch_command(app_dir: &Path, launch_arguments: &[OsString]) -> std::process::Command {
    let mut command = std::process::Command::new(app_dir.join("Zed.exe"));
    command.args(launch_arguments);
    command
}

pub(crate) fn perform_update(
    app_dir: &Path,
    launch: bool,
    launch_arguments: &[OsString],
    on_progress: impl FnMut(),
) -> Result<()> {
    // The Setup flow stages the replacement in install\ before launching this helper. Never
    // touch the live installation if that staged executable is missing.
    anyhow::ensure!(
        app_dir.join("install/Zed.exe").is_file(),
        "No staged Zed update"
    );

    if let Err(error) = release_file_handles(app_dir) {
        log::warn!("Restart Manager failed (will continue anyway): {error:#}");
    }

    if let Err(reason) = clear_old_destinations(app_dir) {
        let attempts = record_deferral(app_dir);
        log::error!("Deferring Zed update (attempt {attempts}): {reason:#}");
        if launch {
            #[allow(clippy::disallowed_methods, reason = "doesn't run in the main binary")]
            let _child = zed_launch_command(app_dir, launch_arguments)
                .spawn()
                .context("Failed to launch Zed after deferring the update")?;
        }
        return Err(anyhow::Error::new(UpdateDeferred { reason, attempts }));
    }

    replace_files(app_dir, on_progress)?;
    let deferrals_file = app_dir.join(DEFERRALS_FILE);
    if let Err(error) = fs::remove_file(&deferrals_file)
        && error.kind() != io::ErrorKind::NotFound
    {
        log::warn!(
            "Could not remove deferral count {}: {error}",
            deferrals_file.display()
        );
    }

    if launch {
        #[allow(clippy::disallowed_methods, reason = "doesn't run in the main binary")]
        let _child = zed_launch_command(app_dir, launch_arguments)
            .spawn()
            .context("Failed to launch Zed after update")?;
    }
    log::info!("Update completed successfully");
    Ok(())
}

#[cfg(test)]
mod test {
    use std::{ffi::OsString, fs, path::Path, process::Child, time::Duration};

    use super::{
        JOBS, UpdateDeferred, clear_old_destinations, perform_update, replace_files,
        zed_launch_command,
    };
    use windows::{
        Win32::{
            Foundation::{CloseHandle, GENERIC_READ, HANDLE},
            Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE,
                OPEN_EXISTING,
            },
        },
        core::PCWSTR,
    };

    #[test]
    fn test_zed_launch_command_preserves_arguments() {
        let arguments = vec![
            OsString::from("--user-data-dir"),
            OsString::from(r"C:\Zed Data"),
        ];
        let command = zed_launch_command(Path::new(r"C:\Program Files\Zed"), &arguments);

        assert_eq!(
            command.get_program(),
            Path::new(r"C:\Program Files\Zed\Zed.exe").as_os_str()
        );
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            arguments
                .iter()
                .map(OsString::as_os_str)
                .collect::<Vec<_>>()
        );
    }

    const REQUIRED: [&str; 4] = ["Zed.exe", "bin/Zed.exe", "bin/zed", "conpty.dll"];

    fn write_installation(directory: &Path, version: &str, hosts: &[&str]) -> anyhow::Result<()> {
        fs::create_dir_all(directory.join("bin"))?;
        for file in REQUIRED {
            fs::write(directory.join(file), version)?;
        }
        for host in hosts {
            let folder = directory.join(host);
            fs::create_dir_all(&folder)?;
            fs::write(folder.join("OpenConsole.exe"), version)?;
        }
        Ok(())
    }

    #[test]
    fn applies_staged_files_and_cleans_up() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let app = directory.path();
        write_installation(app, "old", &["arm64"])?;
        fs::write(app.join("OpenConsole.exe"), "legacy")?;
        write_installation(&app.join("install"), "new", &["x64", "arm64"])?;
        fs::create_dir(app.join("updates"))?;

        let mut progress = 0;
        replace_files(app, || progress += 1)?;
        assert_eq!(progress, JOBS.len());
        assert!(!app.join("OpenConsole.exe").try_exists()?);
        for file in REQUIRED
            .into_iter()
            .chain(["x64/OpenConsole.exe", "arm64/OpenConsole.exe"])
        {
            assert_eq!(fs::read_to_string(app.join(file))?, "new");
        }
        for folder in ["old", "install", "updates"] {
            assert!(!app.join(folder).exists());
        }
        Ok(())
    }

    #[test]
    fn missing_executable_leaves_existing_backups_alone() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let app = directory.path();
        write_installation(&app.join("old"), "backup", &["arm64"])?;
        write_installation(&app.join("install"), "new", &["arm64"])?;

        assert!(replace_files(app, || {}).is_err());
        assert_eq!(fs::read_to_string(app.join("old/Zed.exe"))?, "backup");
        assert_eq!(fs::read_to_string(app.join("install/Zed.exe"))?, "new");
        Ok(())
    }

    /// A file handle opened without FILE_SHARE_DELETE, so neither deletion nor rename is allowed.
    struct HeldFile(HANDLE);

    impl HeldFile {
        fn open(path: &Path) -> anyhow::Result<Self> {
            use std::os::windows::ffi::OsStrExt;

            let path: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let handle = unsafe {
                CreateFileW(
                    PCWSTR::from_raw(path.as_ptr()),
                    GENERIC_READ.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            }?;
            Ok(Self(handle))
        }
    }

    impl Drop for HeldFile {
        fn drop(&mut self) {
            if unsafe { CloseHandle(self.0) }.is_err() {
                log::warn!("Failed to close test file handle");
            }
        }
    }

    struct RunningProcess(Child);

    impl Drop for RunningProcess {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    fn stage_full_update(app: &Path) -> anyhow::Result<()> {
        write_installation(app, "current", &["x64", "arm64"])?;
        write_installation(&app.join("install"), "new", &["x64", "arm64"])?;
        Ok(())
    }

    #[test]
    fn late_failure_restores_existing_directories_and_staged_files() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let app = directory.path();
        let staged = app.join("install");
        write_installation(app, "old", &["x64", "arm64"])?;
        fs::write(app.join("OpenConsole.exe"), "legacy")?;
        write_installation(&staged, "new", &["arm64"])?;
        fs::write(app.join("x64/keep"), "untouched")?;
        fs::remove_file(staged.join("conpty.dll"))?;

        assert!(replace_files(app, || {}).is_err());
        assert_eq!(fs::read_to_string(app.join("OpenConsole.exe"))?, "legacy");
        for file in REQUIRED
            .into_iter()
            .chain(["x64/OpenConsole.exe", "arm64/OpenConsole.exe"])
        {
            assert_eq!(fs::read_to_string(app.join(file))?, "old");
        }
        assert_eq!(fs::read_to_string(app.join("x64/keep"))?, "untouched");
        for file in ["Zed.exe", "bin/Zed.exe", "bin/zed", "arm64/OpenConsole.exe"] {
            assert_eq!(fs::read_to_string(staged.join(file))?, "new");
        }
        assert!(!app.join("old").exists());
        Ok(())
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "test spawns a process from a moved image"
    )]
    #[test]
    fn update_moves_running_leftover_aside_without_terminating_it() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let app = directory.path();
        stage_full_update(app)?;

        let leftover = app.join(r"old\x64\OpenConsole.exe");
        fs::create_dir_all(leftover.parent().unwrap())?;
        let windows_dir = std::env::var_os("WINDIR").expect("WINDIR is set on Windows");
        let powershell =
            Path::new(&windows_dir).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        fs::copy(&powershell, &leftover)?;
        let child = std::process::Command::new(&leftover)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 60",
            ])
            .spawn()?;
        let mut child = RunningProcess(child);
        std::thread::sleep(Duration::from_millis(500));
        anyhow::ensure!(
            child.0.try_wait()?.is_none(),
            "test process exited before update"
        );

        perform_update(app, false, &[], || {})?;
        anyhow::ensure!(
            child.0.try_wait()?.is_none(),
            "update terminated the leftover process"
        );
        assert_eq!(fs::read_to_string(app.join("Zed.exe"))?, "new");
        assert_eq!(fs::read_to_string(app.join(r"x64\OpenConsole.exe"))?, "new");

        let stale_dir = app.join(r"old\stale");
        let stale_files = fs::read_dir(&stale_dir)?
            .flatten()
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        assert_eq!(stale_files.len(), 1);
        assert!(
            stale_files[0]
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("x64-OpenConsole.exe")
        );

        child.0.kill()?;
        child.0.wait()?;
        clear_old_destinations(app)?;
        assert!(!stale_files[0].exists());
        Ok(())
    }

    #[test]
    fn update_defers_when_leftover_cannot_be_renamed_then_retries() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let app = directory.path();
        stage_full_update(app)?;
        let leftover = app.join(r"old\x64\OpenConsole.exe");
        fs::create_dir_all(leftover.parent().unwrap())?;
        fs::write(&leftover, "held")?;
        let held = HeldFile::open(&leftover)?;

        let error = perform_update(app, false, &[], || {}).expect_err("update should defer");
        let deferred = error
            .downcast_ref::<UpdateDeferred>()
            .expect("expected a typed update deferral");
        assert_eq!(deferred.attempts, 1);
        assert!(format!("{error:?}").contains("OpenConsole.exe"));
        assert_eq!(fs::read_to_string(app.join("Zed.exe"))?, "current");
        assert_eq!(fs::read_to_string(app.join("install/Zed.exe"))?, "new");
        assert_eq!(fs::read_to_string(&leftover)?, "held");

        drop(held);
        perform_update(app, false, &[], || {})?;
        assert_eq!(fs::read_to_string(app.join("Zed.exe"))?, "new");
        assert!(!app.join(r"tools\auto_update_helper.deferrals").exists());
        Ok(())
    }

    #[test]
    fn update_without_staged_executable_leaves_installation_untouched() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let app = directory.path();
        fs::write(app.join("Zed.exe"), "current")?;
        fs::create_dir_all(app.join("old/x64"))?;
        fs::write(app.join(r"old\x64\OpenConsole.exe"), "leftover")?;

        assert!(perform_update(app, false, &[], || {}).is_err());
        assert_eq!(fs::read_to_string(app.join("Zed.exe"))?, "current");
        assert_eq!(
            fs::read_to_string(app.join(r"old\x64\OpenConsole.exe"))?,
            "leftover"
        );
        Ok(())
    }
}
