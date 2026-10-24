use std::{
    ffi::{OsStr, OsString},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use windows::{
    Win32::{
        Foundation::{ERROR_MORE_DATA, HWND, LPARAM, WPARAM},
        System::RestartManager::{
            CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmGetList, RmRegisterResources,
            RmShutdown, RmStartSession,
        },
        UI::WindowsAndMessaging::PostMessageW,
    },
    core::{PCWSTR, PWSTR},
};

use crate::windows_impl::WM_JOB_UPDATED;

pub(crate) struct Job {
    pub apply: Box<dyn Fn(&Path) -> Result<()> + Send + Sync>,
    pub rollback: Box<dyn Fn(&Path) -> Result<()> + Send + Sync>,
}

impl Job {
    pub fn mkdir(name: &'static Path) -> Self {
        Job {
            apply: Box::new(move |app_dir| {
                let dir = app_dir.join(name);
                std::fs::create_dir_all(&dir)
                    .context(format!("Failed to create directory {}", dir.display()))
            }),
            rollback: Box::new(move |app_dir| remove_created_dir(app_dir, name)),
        }
    }

    pub fn mkdir_if_exists(name: &'static Path, check: &'static Path) -> Self {
        Job {
            apply: Box::new(move |app_dir| {
                let dir = app_dir.join(name);
                let check = app_dir.join(check);

                if check.exists() {
                    std::fs::create_dir_all(&dir)
                        .context(format!("Failed to create directory {}", dir.display()))?
                }
                Ok(())
            }),
            rollback: Box::new(move |app_dir| remove_created_dir(app_dir, name)),
        }
    }

    pub fn move_file(filename: &'static Path, new_filename: &'static Path) -> Self {
        Job {
            apply: Box::new(move |app_dir| {
                let old_file = app_dir.join(filename);
                let new_file = app_dir.join(new_filename);
                log::info!(
                    "Moving file: {}->{}",
                    old_file.display(),
                    new_file.display()
                );

                std::fs::rename(&old_file, &new_file).context(format!(
                    "Failed to move file {} to {}",
                    old_file.display(),
                    new_file.display()
                ))
            }),
            rollback: Box::new(move |app_dir| {
                let old_file = app_dir.join(filename);
                let new_file = app_dir.join(new_filename);
                log::info!(
                    "Rolling back file move: {}->{}",
                    old_file.display(),
                    new_file.display()
                );

                // A directory rollback that already ran may have removed the destination's parent
                // (e.g. x64\ when restoring a terminal host), so recreate it.
                if let Some(parent) = old_file.parent() {
                    std::fs::create_dir_all(parent)
                        .context(format!("Failed to create directory {}", parent.display()))?;
                }

                std::fs::rename(&new_file, &old_file).context(format!(
                    "Failed to rollback file move {}->{}",
                    new_file.display(),
                    old_file.display()
                ))
            }),
        }
    }

    pub fn move_if_exists(filename: &'static Path, new_filename: &'static Path) -> Self {
        Job {
            apply: Box::new(move |app_dir| {
                let old_file = app_dir.join(filename);
                let new_file = app_dir.join(new_filename);

                if old_file.exists() {
                    log::info!(
                        "Moving file: {}->{}",
                        old_file.display(),
                        new_file.display()
                    );

                    std::fs::rename(&old_file, &new_file).context(format!(
                        "Failed to move file {} to {}",
                        old_file.display(),
                        new_file.display()
                    ))?;
                }

                Ok(())
            }),
            rollback: Box::new(move |app_dir| {
                let old_file = app_dir.join(filename);
                let new_file = app_dir.join(new_filename);

                if new_file.exists() {
                    log::info!(
                        "Rolling back file move: {}->{}",
                        old_file.display(),
                        new_file.display()
                    );

                    // A directory rollback that already ran may have removed the destination's
                    // parent (e.g. x64\ when restoring a terminal host), so recreate it.
                    if let Some(parent) = old_file.parent() {
                        std::fs::create_dir_all(parent)
                            .context(format!("Failed to create directory {}", parent.display()))?;
                    }

                    std::fs::rename(&new_file, &old_file).context(format!(
                        "Failed to rollback file move {}->{}",
                        new_file.display(),
                        old_file.display()
                    ))?
                }

                Ok(())
            }),
        }
    }

    pub fn rmdir_nofail(filename: &'static Path) -> Self {
        Job {
            apply: Box::new(move |app_dir| {
                let filename = app_dir.join(filename);
                log::info!("Removing file: {}", filename.display());
                if let Err(e) = std::fs::remove_dir_all(&filename) {
                    log::warn!("Failed to remove directory: {}", e);
                }

                Ok(())
            }),
            rollback: Box::new(|_| {
                // This job never fails, so its rollback is unreachable; and deleting updates\
                // would remove versions.txt, breaking the retry of a deferred update.
                Ok(())
            }),
        }
    }
}

/// Removes a directory created by a `mkdir` job without touching pre-existing contents: a
/// non-recursive removal can't delete leftovers from an earlier interrupted update, and a
/// non-empty directory is not a rollback failure (the next run's cleanup will retry).
fn remove_created_dir(app_dir: &Path, name: &'static Path) -> Result<()> {
    let dir = app_dir.join(name);
    match std::fs::remove_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("Failed to remove directory {}: {e:#}", dir.display()),
    }
    Ok(())
}

/// The jobs that swap the staged installation over the current one. Shared between production
/// and tests so the tests always exercise the real job list.
fn swap_jobs() -> Vec<Job> {
    fn p(value: &str) -> &Path {
        Path::new(value)
    }
    vec![
        // Move old files
        // Not deleting because installing new files can fail
        Job::mkdir(p("old")),
        Job::move_file(p("Zed.exe"), p("old\\Zed.exe")),
        Job::mkdir(p("old\\bin")),
        // bin\Zed.exe and bin\zed.exe are the same file (NTFS is case-insensitive).
        Job::move_file(p("bin\\Zed.exe"), p("old\\bin\\Zed.exe")),
        Job::move_file(p("bin\\zed"), p("old\\bin\\zed")),
        //
        // TODO: remove after a few weeks once everyone is on the new version and this file never exists
        Job::move_if_exists(p("OpenConsole.exe"), p("old\\OpenConsole.exe")),
        Job::mkdir(p("old\\x64")),
        Job::mkdir(p("old\\arm64")),
        Job::move_if_exists(p("x64\\OpenConsole.exe"), p("old\\x64\\OpenConsole.exe")),
        Job::move_if_exists(
            p("arm64\\OpenConsole.exe"),
            p("old\\arm64\\OpenConsole.exe"),
        ),
        //
        Job::move_file(p("conpty.dll"), p("old\\conpty.dll")),
        // Copy new files
        Job::move_file(p("install\\Zed.exe"), p("Zed.exe")),
        Job::move_file(p("install\\bin\\Zed.exe"), p("bin\\Zed.exe")),
        Job::move_file(p("install\\bin\\zed"), p("bin\\zed")),
        //
        Job::mkdir_if_exists(p("x64"), p("install\\x64")),
        Job::mkdir_if_exists(p("arm64"), p("install\\arm64")),
        Job::move_if_exists(
            p("install\\x64\\OpenConsole.exe"),
            p("x64\\OpenConsole.exe"),
        ),
        Job::move_if_exists(
            p("install\\arm64\\OpenConsole.exe"),
            p("arm64\\OpenConsole.exe"),
        ),
        //
        Job::move_file(p("install\\conpty.dll"), p("conpty.dll")),
    ]
}

/// The jobs that clean up after a successful swap.
fn cleanup_jobs() -> Vec<Job> {
    fn p(value: &str) -> &Path {
        Path::new(value)
    }
    vec![
        // Cleanup installer and updates folder
        Job::rmdir_nofail(p("updates")),
        Job::rmdir_nofail(p("install")),
        // Cleanup old installation
        Job::rmdir_nofail(p("old")),
    ]
}

#[cfg(not(test))]
pub(crate) static JOBS: LazyLock<Vec<Job>> = LazyLock::new(|| {
    let mut jobs = swap_jobs();
    jobs.extend(cleanup_jobs());
    jobs
});

/// A job that fails when ZED_AUTO_UPDATE equals `value`; its rollback sets ZED_AUTO_UPDATE_RB.
#[cfg(test)]
fn fail_on(value: &'static str) -> Job {
    Job {
        apply: Box::new(move |_| {
            std::thread::sleep(Duration::from_millis(1000));
            if let Ok(config) = std::env::var("ZED_AUTO_UPDATE") {
                if config == value {
                    Err(std::io::Error::other("Simulated error")).context("Anyhow!")
                } else {
                    Ok(())
                }
            } else {
                Ok(())
            }
        }),
        rollback: Box::new(move |_| {
            unsafe { std::env::set_var("ZED_AUTO_UPDATE_RB", "rollback1") };
            Ok(())
        }),
    }
}

#[cfg(test)]
pub(crate) static JOBS: LazyLock<Vec<Job>> = LazyLock::new(|| {
    // The production job list (so tests exercise the real swap and its rollback order), with a
    // failure-injecting job at the front (abort before any job ran) and after the swap
    // (failure mid-swap, before cleanup).
    let mut jobs = vec![fail_on("err1")];
    jobs.extend(swap_jobs());
    jobs.push(fail_on("err2"));
    jobs.extend(cleanup_jobs());
    jobs
});

/// A Windows Restart Manager session, used to find the processes holding files and to ask them
/// to release their handles. The session is ended on drop.
struct RmSession {
    handle: u32,
}

impl RmSession {
    /// Starts a new session. Returns `None` (after logging why) if the session could not be
    /// started.
    fn new() -> Option<Self> {
        let mut handle: u32 = 0;
        let mut session_key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
        let result =
            unsafe { RmStartSession(&mut handle, None, PWSTR::from_raw(session_key.as_mut_ptr())) };
        if result.is_err() {
            log::warn!("RmStartSession failed: {result:?}");
            return None;
        }
        Some(Self { handle })
    }

    /// Registers files so that `holders` reports the processes holding them.
    fn register_files(&self, paths: &[PathBuf]) -> bool {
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
        let result = unsafe { RmRegisterResources(self.handle, Some(&pcwstrs), None, None) };
        if result.is_err() {
            log::warn!("RmRegisterResources failed for {paths:?}: {result:?}");
            return false;
        }
        true
    }

    /// The processes holding handles to the registered files, if the query succeeded.
    fn holders(&self) -> Option<Vec<LockHolder>> {
        let mut needed: u32 = 0;
        let mut count: u32 = 0;
        let mut reboot_reasons: u32 = 0;

        // First call without a buffer: ERROR_MORE_DATA means holders were found, with `needed`
        // set to how many.
        let result = unsafe {
            RmGetList(
                self.handle,
                &mut needed,
                &mut count,
                None,
                &mut reboot_reasons,
            )
        };
        if !(result.is_ok() || result == ERROR_MORE_DATA) {
            log::warn!("RmGetList failed: {result:?}");
            return None;
        }
        if needed == 0 {
            return Some(Vec::new());
        }

        // Grow the buffer and retry while the OS reports that not all entries fit.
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
                return Some(
                    infos
                        .iter()
                        .take(written as usize)
                        .map(|info| LockHolder {
                            pid: info.Process.dwProcessId,
                            name: wide_string(&info.strAppName),
                        })
                        .collect(),
                );
            }
            if result != ERROR_MORE_DATA || needed <= written {
                log::warn!("RmGetList failed: {result:?}");
                return None;
            }
            infos.resize(needed as usize, RM_PROCESS_INFO::default());
        }
    }
}

impl Drop for RmSession {
    fn drop(&mut self) {
        if unsafe { RmEndSession(self.handle) }.is_err() {
            log::warn!("Failed to end Restart Manager session {}", self.handle);
        }
    }
}

/// Converts a null-terminated (or full) wide string buffer to a String.
fn wide_string(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

/// A process holding a handle to a file.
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

/// The processes holding handles to `path`, for diagnostics. Empty if none or if Restart Manager
/// could not be queried (which is logged).
fn lock_holders(path: &Path) -> Vec<LockHolder> {
    let Some(session) = RmSession::new() else {
        return Vec::new();
    };
    if !session.register_files(&[path.to_path_buf()]) {
        return Vec::new();
    }
    session.holders().unwrap_or_default()
}

/// Attempts to use Windows Restart Manager to release file handles held by other processes
/// (e.g., Explorer.exe) on the files we need to move during the update.
///
/// This is a best-effort operation - if it fails, we'll still try the update and rely on
/// the retry logic.
fn release_file_handles(app_dir: &Path) -> Result<()> {
    // Files that commonly get locked by Explorer or other processes
    let files_to_release: Vec<PathBuf> = ["Zed.exe", "bin\\Zed.exe", "bin\\zed", "conpty.dll"]
        .iter()
        .map(|name| app_dir.join(name))
        .filter(|path| path.exists())
        .collect();
    if files_to_release.is_empty() {
        log::info!("No files to release handles for");
        return Ok(());
    }

    log::info!("Attempting to release file handles using Restart Manager...");
    let session = RmSession::new().context("RmStartSession failed")?;
    anyhow::ensure!(
        session.register_files(&files_to_release),
        "RmRegisterResources failed"
    );
    let holders = session.holders().context("RmGetList failed")?;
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

    // Request processes to release their handles
    // RmShutdown with flags=0 asks applications to release handles gracefully
    // For Explorer, this typically releases icon cache handles without closing Explorer
    let result = unsafe { RmShutdown(session.handle, 0, None) };
    if result.is_err() {
        anyhow::bail!("RmShutdown failed: {result:?}");
    }

    log::info!("Successfully requested handle release");
    Ok(())
}

/// The paths inside `old\` that the swap renames onto. Normally `old\` is gone after an update,
/// but its cleanup is best-effort, so leftovers from an earlier update may still sit there.
const OLD_DESTINATIONS: &[&str] = &[
    "Zed.exe",
    "bin\\Zed.exe",
    "bin\\zed",
    "OpenConsole.exe",
    "x64\\OpenConsole.exe",
    "arm64\\OpenConsole.exe",
    "conpty.dll",
];

/// Where leftovers that can't be deleted are moved, so they no longer block the swap.
const STALE_DIR: &str = "old\\stale";

/// Makes sure the swap can rename onto the `old\` destinations, by removing leftovers from an
/// earlier update.
///
/// A leftover is usually locked because a process is still running from it, e.g. a terminal host
/// (`x64\OpenConsole.exe`) that outlived Zed and was moved into `old\` by the previous update. A
/// running image can't be deleted or replaced, which made the swap fail mid-way, but it can be
/// renamed, so such files are moved aside into `old\stale\`. Nothing is terminated: the process
/// holding the file may be a CLI waiting as a git editor or another Zed instance still running
/// from `old\Zed.exe`. Stale files are deleted by a later update once released.
///
/// Fails only if a leftover can be neither deleted nor moved (a process opened it without
/// `FILE_SHARE_DELETE`); the update must then be deferred.
fn clear_old_destinations(app_dir: &Path) -> Result<()> {
    let old_dir = app_dir.join("old");
    let stale_dir = app_dir.join(STALE_DIR);
    remove_released_stale_files(&stale_dir);

    // Unique per run, so a file set aside by an earlier run that is still locked is never a
    // rename target.
    let run_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();

    let mut blocked = Vec::new();
    for name in OLD_DESTINATIONS {
        let path = old_dir.join(name);
        if std::fs::symlink_metadata(&path).is_err() {
            continue;
        }
        let delete_error = match std::fs::remove_file(&path) {
            Ok(()) => {
                log::info!("Removed leftover {}", path.display());
                continue;
            }
            Err(e) => e,
        };

        let stale_path = stale_dir.join(format!("{run_id}-{}", name.replace('\\', "-")));
        let moved =
            std::fs::create_dir_all(&stale_dir).and_then(|()| std::fs::rename(&path, &stale_path));
        match moved {
            Ok(()) => log::info!(
                "Moved leftover {} aside to {} (it could not be deleted: {delete_error})",
                path.display(),
                stale_path.display()
            ),
            Err(move_error) => {
                log::error!(
                    "Leftover {} can be neither deleted ({delete_error}) nor moved aside ({move_error})",
                    path.display()
                );
                blocked.push(path);
            }
        }
    }

    if blocked.is_empty() {
        return Ok(());
    }

    let descriptions: Vec<String> = blocked
        .iter()
        .map(|path| {
            let holders = lock_holders(path);
            if holders.is_empty() {
                path.display().to_string()
            } else {
                let holders: Vec<String> = holders.iter().map(ToString::to_string).collect();
                format!("{} (held by {})", path.display(), holders.join(", "))
            }
        })
        .collect();
    anyhow::bail!(
        "files left over from a previous update are in use: {}",
        descriptions.join("; ")
    )
}

/// Deletes the files in `old\stale\` whose processes have exited since they were set aside.
fn remove_released_stale_files(stale_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(stale_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match std::fs::remove_file(&path) {
            Ok(()) => log::info!("Removed stale file {}", path.display()),
            Err(e) => log::info!("Stale file {} is still in use: {e}", path.display()),
        }
    }
}

/// Records that an update was deferred and returns how many times it has been in a row. The
/// count lives in `updates\` and is removed with it once an update completes.
fn record_deferral(app_dir: &Path) -> u32 {
    let path = app_dir.join(DEFERRALS_FILE);
    let attempts = std::fs::read_to_string(&path)
        .ok()
        .and_then(|count| count.trim().parse::<u32>().ok())
        .unwrap_or(0)
        .saturating_add(1);
    if let Err(e) = std::fs::write(&path, attempts.to_string()) {
        log::warn!(
            "Failed to record update deferral in {}: {e}",
            path.display()
        );
    }
    attempts
}

const DEFERRALS_FILE: &str = "updates\\deferrals.txt";

/// After this many deferrals in a row, a deferral at quit time is shown to the user instead of
/// only being logged, so an update that can never complete doesn't go unnoticed.
pub(crate) const DEFERRAL_NOTICE_THRESHOLD: u32 = 3;

/// An update that was deferred because files are still in use; the swap will be retried when
/// Zed exits next. A distinct error type so callers can tell a deferral apart from a real
/// failure.
#[derive(Debug)]
pub(crate) struct UpdateDeferred {
    pub(crate) reason: anyhow::Error,
    /// How many times in a row the update has been deferred, including this one.
    pub(crate) attempts: u32,
}

impl std::fmt::Display for UpdateDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The reason is not repeated here; source() already surfaces it in chains.
        write!(
            f,
            "The update was postponed (attempt {}) and will be retried the next time Zed exits. \
             Restarting Windows releases the files.",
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
    hwnd: Option<isize>,
    launch: bool,
    launch_arguments: &[OsString],
) -> Result<()> {
    let hwnd = hwnd.map(|ptr| HWND(ptr as _));

    // The app only runs us when an update has been staged (the installer writes the new files to
    // install\ and records the version in updates\versions.txt). Refuse to touch anything if there
    // is nothing to install: running the swap anyway would move the current installation into old\
    // with nothing to replace it.
    let versions_file = app_dir.join("updates\\versions.txt");
    if !versions_file.exists() {
        anyhow::bail!(
            "No pending update found ({} is missing)",
            versions_file.display()
        );
    }

    // Try to release file handles before starting the update
    if let Err(e) = release_file_handles(app_dir) {
        log::warn!("Restart Manager failed (will continue anyway): {e:#}");
    }

    // Before moving anything, clear the old\ paths the swap renames onto. If a leftover there
    // can't be removed, defer the update: the installation is left untouched and the swap will
    // be retried when Zed exits.
    if let Err(reason) = clear_old_destinations(app_dir) {
        let attempts = record_deferral(app_dir);
        log::error!("Deferring Zed update (attempt {attempts}): {reason:#}");
        if launch {
            // Don't leave the user without an editor: start the currently installed version;
            // the swap will be retried when it exits.
            #[allow(clippy::disallowed_methods, reason = "doesn't run in the main binary")]
            let _child = zed_launch_command(app_dir, launch_arguments)
                .spawn()
                .context("Failed to launch Zed after deferring the update")?;
        }
        return Err(anyhow::Error::new(UpdateDeferred { reason, attempts }));
    }

    let mut last_successful_job = None;
    'outer: for (i, job) in JOBS.iter().enumerate() {
        let start = Instant::now();
        loop {
            if start.elapsed().as_secs() > 2 {
                log::error!("Timed out, rolling back");
                break 'outer;
            }
            match (job.apply)(app_dir) {
                Ok(_) => {
                    last_successful_job = Some(i);
                    unsafe { PostMessageW(hwnd, WM_JOB_UPDATED, WPARAM(0), LPARAM(0))? };
                    break;
                }
                Err(err) => match err.downcast_ref::<std::io::Error>() {
                    Some(io_err) => match io_err.kind() {
                        std::io::ErrorKind::NotFound => {
                            log::error!("Operation failed with file not found, aborting: {err:#}");
                            break 'outer;
                        }
                        _ => {
                            log::error!("Operation failed (retrying): {err:#}");
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    },
                    None => {
                        log::error!("Operation failed with unexpected error, aborting: {err:#}");
                        break 'outer;
                    }
                },
            }
        }
    }

    if last_successful_job
        .map(|job| job != JOBS.len() - 1)
        .unwrap_or(true)
    {
        let Some(last_successful_job) = last_successful_job else {
            anyhow::bail!("Autoupdate failed, nothing to rollback");
        };

        // Roll back every applied job. If one rollback fails (e.g. a directory that can't be
        // removed because a process is holding a file in it), keep rolling back the rest:
        // restoring the moved executables is what keeps Zed launchable.
        let mut failed_rollbacks = Vec::new();
        for i in (0..=last_successful_job).rev() {
            let job = &JOBS[i];
            if let Err(e) = (job.rollback)(app_dir) {
                log::error!("Rolling back job {i} failed: {e:#}");
                failed_rollbacks.push(i);
            }
        }

        if !failed_rollbacks.is_empty() {
            anyhow::bail!(
                "Autoupdate failed, and {} rollback(s) also failed (jobs {failed_rollbacks:?}), so the app might be left in an inconsistent state",
                failed_rollbacks.len()
            );
        }

        anyhow::bail!("Autoupdate failed, rollback successful");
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
    use std::{
        ffi::{OsStr, OsString},
        os::windows::ffi::OsStrExt,
        path::Path,
        time::{Duration, Instant},
    };

    use super::{
        UpdateDeferred, clear_old_destinations, lock_holders, perform_update, zed_launch_command,
    };

    // `perform_update` tests read and set process-wide environment variables (the test jobs
    // simulate failures via ZED_AUTO_UPDATE), so they must not run concurrently.
    static PERFORM_UPDATE_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Makes `app_dir` look like an installed Zed with a staged update, so the production job
    /// list can run against it.
    fn stage_test_update(app_dir: &Path) {
        // Current installation.
        std::fs::write(app_dir.join("Zed.exe"), b"current-zed").unwrap();
        std::fs::create_dir_all(app_dir.join("bin")).unwrap();
        std::fs::write(app_dir.join("bin\\Zed.exe"), b"current-bin-zed").unwrap();
        std::fs::write(app_dir.join("bin\\zed"), b"current-bin-zed-script").unwrap();
        std::fs::write(app_dir.join("conpty.dll"), b"current-conpty").unwrap();
        std::fs::create_dir_all(app_dir.join("x64")).unwrap();
        std::fs::write(app_dir.join("x64\\OpenConsole.exe"), b"current-x64").unwrap();
        std::fs::create_dir_all(app_dir.join("arm64")).unwrap();
        std::fs::write(app_dir.join("arm64\\OpenConsole.exe"), b"current-arm64").unwrap();

        // Staged update.
        std::fs::create_dir_all(app_dir.join("updates")).unwrap();
        std::fs::write(app_dir.join("updates\\versions.txt"), "test").unwrap();
        std::fs::create_dir_all(app_dir.join("install\\bin")).unwrap();
        std::fs::write(app_dir.join("install\\Zed.exe"), b"new-zed").unwrap();
        std::fs::write(app_dir.join("install\\bin\\Zed.exe"), b"new-bin-zed").unwrap();
        std::fs::write(app_dir.join("install\\bin\\zed"), b"new-bin-zed-script").unwrap();
        std::fs::write(app_dir.join("install\\conpty.dll"), b"new-conpty").unwrap();
        std::fs::create_dir_all(app_dir.join("install\\x64")).unwrap();
        std::fs::write(app_dir.join("install\\x64\\OpenConsole.exe"), b"new-x64").unwrap();
        std::fs::create_dir_all(app_dir.join("install\\arm64")).unwrap();
        std::fs::write(
            app_dir.join("install\\arm64\\OpenConsole.exe"),
            b"new-arm64",
        )
        .unwrap();
    }

    /// A spawned process that is killed if the test ends before it exits, so a failed
    /// assertion can't leave it running.
    struct StrayProcess {
        child: std::process::Child,
        exited: bool,
    }

    impl StrayProcess {
        /// Waits up to `timeout` for the process to exit, returning whether it did.
        fn wait_exited(&mut self, timeout: Duration) -> bool {
            let start = Instant::now();
            while start.elapsed() < timeout {
                match self.child.try_wait() {
                    Ok(Some(_)) => {
                        self.exited = true;
                        return true;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        log::warn!("Failed to wait for stray test process: {e}");
                        return false;
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            false
        }
    }

    impl Drop for StrayProcess {
        fn drop(&mut self) {
            if self.exited {
                return;
            }
            if let Err(e) = self.child.kill() {
                log::warn!("Failed to kill stray test process: {e}");
            }
        }
    }

    use windows::{
        Win32::{
            Foundation::{CloseHandle, GENERIC_READ},
            Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE,
                OPEN_EXISTING,
            },
        },
        core::PCWSTR,
    };

    /// Opens `path` without `FILE_SHARE_DELETE`, so it can be neither deleted nor renamed while
    /// the returned handle is open, like a scanner or indexer holding it would.
    struct HeldFile(windows::Win32::Foundation::HANDLE);

    impl HeldFile {
        fn open(path: &Path) -> Self {
            let wide_path: Vec<u16> = OsStr::new(path.as_os_str())
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let handle = unsafe {
                CreateFileW(
                    PCWSTR::from_raw(wide_path.as_ptr()),
                    GENERIC_READ.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            }
            .unwrap();
            Self(handle)
        }
    }

    impl Drop for HeldFile {
        fn drop(&mut self) {
            if unsafe { CloseHandle(self.0) }.is_err() {
                log::warn!("Failed to close test file handle");
            }
        }
    }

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

    #[test]
    fn test_perform_update() {
        let _guard = PERFORM_UPDATE_MUTEX.lock().unwrap();

        // A full swap succeeds and leaves the new installation in place.
        let app_dir = tempfile::tempdir().unwrap();
        stage_test_update(app_dir.path());
        assert!(perform_update(app_dir.path(), None, false, &[]).is_ok());
        assert_eq!(
            std::fs::read(app_dir.path().join("Zed.exe")).unwrap(),
            b"new-zed"
        );
        assert_eq!(
            std::fs::read(app_dir.path().join("x64\\OpenConsole.exe")).unwrap(),
            b"new-x64"
        );
        assert!(!app_dir.path().join("old").exists());

        // A failure before any job ran leaves everything untouched.
        let app_dir = tempfile::tempdir().unwrap();
        stage_test_update(app_dir.path());
        unsafe { std::env::set_var("ZED_AUTO_UPDATE", "err1") };
        let ret = perform_update(app_dir.path(), None, false, &[]);
        assert!(
            ret.is_err_and(|e| e.to_string().as_str() == "Autoupdate failed, nothing to rollback")
        );
        assert_eq!(
            std::fs::read(app_dir.path().join("Zed.exe")).unwrap(),
            b"current-zed"
        );
        assert!(!app_dir.path().join("old").exists());

        // A failure mid-swap rolls back every job and restores the current installation,
        // including files whose destination directory was removed by an earlier rollback.
        let app_dir = tempfile::tempdir().unwrap();
        stage_test_update(app_dir.path());
        unsafe { std::env::set_var("ZED_AUTO_UPDATE", "err2") };
        let ret = perform_update(app_dir.path(), None, false, &[]);
        assert!(
            ret.is_err_and(|e| e.to_string().as_str() == "Autoupdate failed, rollback successful")
        );
        assert!(std::env::var("ZED_AUTO_UPDATE_RB").is_ok_and(|e| e == "rollback1"));
        // The install\x64 move rollback emptied x64\, then the mkdir_if_exists(x64) rollback
        // removed it; the old\x64\OpenConsole.exe move rollback must recreate it.
        assert_eq!(
            std::fs::read(app_dir.path().join("x64\\OpenConsole.exe")).unwrap(),
            b"current-x64"
        );
        assert_eq!(
            std::fs::read(app_dir.path().join("Zed.exe")).unwrap(),
            b"current-zed"
        );
        assert!(!app_dir.path().join("old").exists());

        // The test jobs read these process-wide variables; clear them so other tests are not
        // affected.
        unsafe {
            std::env::remove_var("ZED_AUTO_UPDATE");
            std::env::remove_var("ZED_AUTO_UPDATE_RB");
        }
    }

    #[test]
    fn test_perform_update_without_staged_update_fails_cleanly() {
        let app_dir = tempfile::tempdir().unwrap();
        let root = app_dir.path();
        std::fs::write(root.join("Zed.exe"), b"").unwrap();

        // Running the helper without a staged update must refuse to touch anything instead of
        // moving the current installation into old\ with nothing to replace it.
        let err = perform_update(root, None, false, &[])
            .expect_err("should refuse to run without a staged update");
        assert!(err.to_string().contains("No pending update"));
        assert!(
            root.join("Zed.exe").exists(),
            "installation must be untouched"
        );
        assert!(!root.join("old").exists(), "no job may have run");
    }

    #[test]
    fn test_clear_old_destinations_removes_unlocked_leftovers() {
        let app_dir = tempfile::tempdir().unwrap();
        let leftover = app_dir.path().join("old\\x64\\OpenConsole.exe");
        std::fs::create_dir_all(leftover.parent().unwrap()).unwrap();
        std::fs::write(&leftover, b"").unwrap();

        clear_old_destinations(app_dir.path()).unwrap();
        assert!(!leftover.exists());
        assert!(!app_dir.path().join("old\\stale").exists());
    }

    #[test]
    fn test_lock_holders_reports_holder() {
        let app_dir = tempfile::tempdir().unwrap();
        let file = app_dir.path().join("old\\Zed.exe");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"").unwrap();

        // Open the file so Restart Manager reports this process as holding it.
        let _held = HeldFile::open(&file);

        // Restart Manager may take a moment to notice the new handle.
        let mut holders = Vec::new();
        for _ in 0..20 {
            holders = lock_holders(&file);
            if !holders.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            holders
                .iter()
                .any(|holder| holder.pid == std::process::id()),
            "expected {} to be reported as held by our own process",
            file.display()
        );
    }

    /// A leftover that can be neither deleted nor moved (opened without `FILE_SHARE_DELETE`)
    /// defers the update, leaving the installation untouched and counting the deferral.
    #[test]
    fn test_perform_update_defers_when_leftover_is_held() {
        let _guard = PERFORM_UPDATE_MUTEX.lock().unwrap();
        let app_dir = tempfile::tempdir().unwrap();
        let root = app_dir.path();
        stage_test_update(root);

        let leftover = root.join("old\\x64\\OpenConsole.exe");
        std::fs::create_dir_all(leftover.parent().unwrap()).unwrap();
        std::fs::write(&leftover, b"leftover").unwrap();
        let held = HeldFile::open(&leftover);

        for attempt in 1..=2 {
            let err = perform_update(root, None, false, &[]).expect_err("update should defer");
            let deferred = err
                .downcast_ref::<UpdateDeferred>()
                .expect("error should be a deferral");
            assert_eq!(deferred.attempts, attempt);
            assert!(
                format!("{err:?}").contains("OpenConsole.exe"),
                "the deferral should name the held file: {err:?}"
            );
        }

        // Nothing was moved.
        assert_eq!(std::fs::read(root.join("Zed.exe")).unwrap(), b"current-zed");
        assert_eq!(
            std::fs::read(root.join("install\\Zed.exe")).unwrap(),
            b"new-zed"
        );
        assert_eq!(std::fs::read(&leftover).unwrap(), b"leftover");
        assert!(root.join("updates\\versions.txt").exists());

        // Once the file is released, the retry completes.
        drop(held);
        perform_update(root, None, false, &[]).expect("retry should complete");
        assert_eq!(std::fs::read(root.join("Zed.exe")).unwrap(), b"new-zed");
        assert!(!root.join("old").exists());
        assert!(!root.join("updates").exists());
    }

    /// Regression test for the incident where a leftover `old\x64\OpenConsole.exe` held by a
    /// process running from it made the update fail mid-swap and the rollback strand `Zed.exe`
    /// in `old\`, making the app disappear. The leftover must now be moved aside, without
    /// terminating the process running from it, and the swap must complete.
    #[allow(
        clippy::disallowed_methods,
        reason = "test spawns a process running from a leftover"
    )]
    #[test]
    fn test_perform_update_moves_running_leftover_aside() {
        let _guard = PERFORM_UPDATE_MUTEX.lock().unwrap();
        let app_dir = tempfile::tempdir().unwrap();
        let root = app_dir.path();
        stage_test_update(root);

        // A leftover from a previous update, with a process running from it: a copy of
        // powershell.exe living in old\x64, like a terminal host that outlived Zed. Its image
        // lock keeps the file from being deleted or replaced.
        let leftover = root.join("old\\x64\\OpenConsole.exe");
        std::fs::create_dir_all(leftover.parent().unwrap()).unwrap();
        let system_powershell = Path::new(&std::env::var("WINDIR").unwrap())
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        std::fs::copy(&system_powershell, &leftover).unwrap();

        let mut stray = StrayProcess {
            child: std::process::Command::new(&leftover)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Start-Sleep -Seconds 120",
                ])
                .spawn()
                .unwrap(),
            exited: false,
        };

        // Wait until the image is locked: deleting a running image fails.
        let mut locked = false;
        for _ in 0..50 {
            if !lock_holders(&leftover).is_empty() {
                locked = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(locked, "the process should be holding the leftover file");

        perform_update(root, None, false, &[])
            .expect("update should complete after moving the leftover aside");

        // The swap renamed onto the leftover's path and the new file took its place.
        assert_eq!(
            std::fs::read(root.join("x64\\OpenConsole.exe")).unwrap(),
            b"new-x64"
        );
        assert_eq!(std::fs::read(root.join("Zed.exe")).unwrap(), b"new-zed");

        // The process was left alone and its image now sits in old\stale\.
        assert!(
            !stray.wait_exited(Duration::from_millis(500)),
            "the process running from the leftover must not be terminated"
        );
        let stale: Vec<_> = std::fs::read_dir(root.join("old\\stale"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(stale.len(), 1, "stale files: {stale:?}");
        assert!(stale[0].ends_with("x64-OpenConsole.exe"), "{stale:?}");

        // Once the process exits, the next update deletes the stale file.
        stray.child.kill().unwrap();
        assert!(stray.wait_exited(Duration::from_secs(5)));
        clear_old_destinations(root).unwrap();
        assert_eq!(
            std::fs::read_dir(root.join("old\\stale")).unwrap().count(),
            0
        );
    }
}
