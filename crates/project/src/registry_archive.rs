use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use fs::{FileLock, FileLockKind, Fs, RemoveOptions, RenameOptions};
use futures::StreamExt;
use github_releases::ServerAsset;
use gpui::BackgroundExecutor;
use http_client::HttpClient;
use itertools::Itertools as _;
use percent_encoding::percent_decode_str;
use sha2::{Digest, Sha256};
use url::Url;
use util::ResultExt as _;

pub(crate) struct ArchiveSpec<'a> {
    pub version: &'a str,
    pub url: &'a str,
    pub sha256: Option<&'a str>,
    pub asset: ServerAsset,
}

pub(crate) struct InstalledArchive {
    pub directory: PathBuf,
    pub lease: Option<InstallationLease>,
}

impl ArchiveSpec<'_> {
    pub async fn ensure_installed(
        self,
        base_dir: &Path,
        fs: &dyn Fs,
        http_client: Arc<dyn HttpClient>,
        executor: &BackgroundExecutor,
        on_installing: impl FnOnce(),
    ) -> Result<InstalledArchive> {
        fs.create_dir(base_dir).await?;
        let directory = self.version_dir(base_dir);
        // Take the lease before checking the cache so another process can't retire
        // the installation between the check and launch. On filesystems without
        // locking we can still run, but cleanup won't retire what it can't lock.
        let lease = InstallationLease::acquire(fs, &directory).await.log_err();
        let installed = InstalledArchive { directory, lease };
        if fs.is_dir(&installed.directory).await {
            return Ok(installed);
        }

        on_installing();
        // Installing replaces the directory. Another process may have finished the
        // install and started using it while we waited for the lock.
        let _installation_lock = fs
            .lock_file(&base_dir.join("install.lock"), FileLockKind::Exclusive)
            .await
            .log_err();
        if fs.is_dir(&installed.directory).await {
            return Ok(installed);
        }

        let sha256 = match self.sha256 {
            Some(digest) => Some(digest.to_owned()),
            None => github_release_asset_sha256(self.url, http_client.clone()).await,
        };
        github_releases::download_server_asset(
            executor,
            http_client,
            self.url,
            sha256.as_deref(),
            &installed.directory,
            self.asset,
        )
        .await?;
        Ok(installed)
    }

    fn version_dir(&self, base_dir: &Path) -> PathBuf {
        let version = sanitize_path_component(self.version);
        let version_hash = format!("{:x}", Sha256::digest(self.version.as_bytes()));
        // Only use the registry's checksum here. Looking up GitHub's digest before
        // checking the cache would make a cached launch depend on the network.
        let mut archive_hasher = Sha256::new();
        archive_hasher.update(self.url.as_bytes());
        if let Some(sha256) = self.sha256 {
            archive_hasher.update(b"\0sha256:");
            archive_hasher.update(sha256.to_ascii_lowercase().as_bytes());
        }
        let archive_hash = format!("{:x}", archive_hasher.finalize());
        base_dir.join(format!(
            "{VERSION_PREFIX}{version}_{}_{}_{ARCHIVE_CACHE_FORMAT_VERSION}",
            &version_hash[..16],
            &archive_hash[..16],
        ))
    }
}

async fn github_release_asset_sha256(
    archive_url: &str,
    http_client: Arc<dyn HttpClient>,
) -> Option<String> {
    let url = Url::parse(archive_url).ok()?;
    if url.scheme() != "https" || url.host_str()? != "github.com" {
        return None;
    }

    let (owner, repo, "releases", "download", tag, asset) = url
        .path()
        .strip_prefix('/')?
        .splitn(6, '/')
        .collect_tuple()?
    else {
        return None;
    };
    let tag = percent_decode_str(tag).decode_utf8().ok()?;
    let asset_name = percent_decode_str(asset).decode_utf8().ok()?;
    let release =
        github_releases::get_release_by_tag_name(&format!("{owner}/{repo}"), &tag, http_client)
            .await
            .ok()?;
    release
        .assets
        .into_iter()
        .find(|asset| asset.name == asset_name)?
        .digest
}

pub(crate) fn sanitize_path_component(input: &str) -> String {
    let sanitized = input
        .chars()
        .map(|character| match character {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => character,
            _ => '-',
        })
        .collect::<String>();

    if sanitized.is_empty() {
        "unknown".to_string()
    } else {
        sanitized
    }
}

const VERSION_PREFIX: &str = "v_";
// Bumping this retires every cached installation, which is how a bundle that an
// older build extracted incorrectly gets replaced instead of reused.
const ARCHIVE_CACHE_FORMAT_VERSION: u8 = 2;
const LEASE_EXTENSION: &str = "lease";
// A stale version is renamed before deletion so a partial deletion never looks installed.
const RETIRED_PREFIX: &str = "retired_";

/// A shared lock next to a version's directory keeps it alive across Zed processes.
/// Hold this until the server exits.
#[derive(Clone, Debug)]
pub struct InstallationLease {
    pub(crate) path: Arc<Path>,
    _lock: Arc<FileLock>,
}

impl InstallationLease {
    pub async fn acquire(fs: &dyn Fs, version_dir: &Path) -> Result<Self> {
        let base_dir = version_dir
            .parent()
            .with_context(|| format!("{version_dir:?} has no parent directory"))?;
        let path = version_dir.with_added_extension(LEASE_EXTENSION);
        let _leases_lock = lock_installation_leases(fs, base_dir).await?;
        let lock = fs.lock_file(&path, FileLockKind::Shared).await?;
        Ok(Self {
            path: path.into(),
            _lock: Arc::new(lock),
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn is_held_for(fs: &dyn Fs, version_dir: &Path) -> Result<bool> {
        let path = version_dir.with_added_extension(LEASE_EXTENSION);
        let lock = fs.try_lock_file(&path, FileLockKind::Exclusive).await?;
        Ok(lock.is_none())
    }
}

/// Serialize taking and removing leases so that a lease file is never removed
/// between being opened and locked.
async fn lock_installation_leases(fs: &dyn Fs, base_dir: &Path) -> Result<FileLock> {
    fs.lock_file(&base_dir.join("leases.lock"), FileLockKind::Exclusive)
        .await
}

#[derive(Default)]
struct StaleArchiveCacheEntries {
    version_dirs: Vec<PathBuf>,
    // Failed installations and older Zed builds can leave leases without a version.
    orphaned_lease_paths: Vec<PathBuf>,
    // An interrupted cleanup may have retired a version but not finished deleting it.
    retired_dirs: Vec<PathBuf>,
}

/// Only retire older installations once the caller has validated the new server's entry point.
pub(crate) async fn remove_stale_versions(
    fs: &dyn Fs,
    base_dir: &Path,
    current_version_dir: &Path,
) -> Result<()> {
    let stale = stale_archive_cache_entries(fs, base_dir, current_version_dir).await?;
    // These go first so that a version retired again doesn't collide with them.
    remove_retired_dirs(fs, stale.retired_dirs).await;
    if stale.orphaned_lease_paths.is_empty() && stale.version_dirs.is_empty() {
        return Ok(());
    }

    let mut retired_dirs = Vec::new();
    {
        let _leases_lock = lock_installation_leases(fs, base_dir).await?;
        for lease_path in stale.orphaned_lease_paths {
            remove_orphaned_lease(fs, lease_path).await.log_err();
        }
        for version_dir in stale.version_dirs {
            // A version that can't be retired must not keep the others on disk.
            if let Some(retired_dir) = retire_if_unleased(fs, &version_dir)
                .await
                .log_err()
                .flatten()
            {
                retired_dirs.push(retired_dir);
            }
        }
    }
    // Launching a server waits for the lock on the leases, and deleting a version can
    // take a while, so the versions are deleted only after the lock is released.
    remove_retired_dirs(fs, retired_dirs).await;
    Ok(())
}

async fn retire_if_unleased(fs: &dyn Fs, version_dir: &Path) -> Result<Option<PathBuf>> {
    let lease_path = version_dir.with_added_extension(LEASE_EXTENSION);
    let Some(_lease_lock) = fs
        .try_lock_file(&lease_path, FileLockKind::Exclusive)
        .await?
    else {
        log::info!("keeping {version_dir:?}: a server is still running from it");
        return Ok(None);
    };

    let mut file_name = std::ffi::OsString::from(RETIRED_PREFIX);
    file_name.push(
        version_dir
            .file_name()
            .with_context(|| format!("{version_dir:?} has no directory name"))?,
    );
    let retired_dir = version_dir.with_file_name(file_name);
    fs.rename(version_dir, &retired_dir, RenameOptions::default())
        .await
        .with_context(|| format!("retiring stale archive cache directory {version_dir:?}"))?;
    // A lease file that stays behind is removed as an orphan by a later cleanup.
    fs.remove_file(&lease_path, RemoveOptions::default())
        .await
        .with_context(|| format!("removing {lease_path:?}"))
        .log_err();
    Ok(Some(retired_dir))
}

async fn remove_retired_dirs(fs: &dyn Fs, retired_dirs: Vec<PathBuf>) {
    for retired_dir in retired_dirs {
        fs.remove_dir(
            &retired_dir,
            RemoveOptions {
                recursive: true,
                ignore_if_not_exists: true,
            },
        )
        .await
        .with_context(|| format!("removing retired archive cache directory {retired_dir:?}"))
        .log_err();
    }
}

async fn orphaned_lease_path(fs: &dyn Fs, mut path: PathBuf) -> Option<PathBuf> {
    path.set_extension("");
    if fs.is_dir(&path).await {
        return None;
    }
    path.add_extension(LEASE_EXTENSION);
    Some(path)
}

async fn remove_orphaned_lease(fs: &dyn Fs, lease_path: PathBuf) -> Result<()> {
    let Some(_lease_lock) = fs
        .try_lock_file(&lease_path, FileLockKind::Exclusive)
        .await?
    else {
        // The version is being installed.
        return Ok(());
    };
    // The version may have been installed since the lease files were listed.
    let Some(lease_path) = orphaned_lease_path(fs, lease_path).await else {
        return Ok(());
    };
    fs.remove_file(&lease_path, RemoveOptions::default())
        .await
        .with_context(|| format!("removing {lease_path:?}"))
}

async fn stale_archive_cache_entries(
    fs: &dyn Fs,
    base_dir: &Path,
    current_version_dir: &Path,
) -> Result<StaleArchiveCacheEntries> {
    let mut stale = StaleArchiveCacheEntries::default();
    let current_mtime = fs
        .metadata(current_version_dir)
        .await
        .with_context(|| format!("reading metadata for {current_version_dir:?}"))?
        .with_context(|| format!("missing metadata for {current_version_dir:?}"))?
        .mtime;

    let mut entries = fs
        .read_dir(base_dir)
        .await
        .with_context(|| format!("reading archive cache directory {base_dir:?}"))?;

    while let Some(entry) = entries.next().await {
        let entry = entry.with_context(|| format!("reading entry in {base_dir:?}"))?;
        if entry == current_version_dir {
            continue;
        }
        let Some(entry_name) = entry.file_name() else {
            continue;
        };
        let entry_name = entry_name.to_string_lossy();
        let is_retired = entry_name.starts_with(RETIRED_PREFIX);
        if !is_retired && !entry_name.starts_with(VERSION_PREFIX) {
            continue;
        }

        let Some(entry_metadata) = fs.metadata(&entry).await.log_err().flatten() else {
            continue;
        };
        if is_retired {
            if entry_metadata.is_dir {
                stale.retired_dirs.push(entry);
            }
        } else if entry_metadata.is_dir {
            // A concurrent install can finish after we read the current version's mtime.
            if current_mtime.bad_is_greater_than(entry_metadata.mtime) {
                stale.version_dirs.push(entry);
            }
        } else if entry.extension().is_some_and(|ext| ext == LEASE_EXTENSION)
            && let Some(lease_path) = orphaned_lease_path(fs, entry).await
        {
            stale.orphaned_lease_paths.push(lease_path);
        }
    }
    Ok(stale)
}

#[cfg(test)]
mod tests {
    use super::*;
    use github_releases::AssetKind;
    use gpui::TestAppContext;
    use http_client::{AsyncBody, FakeHttpClient, Response};

    #[gpui::test]
    async fn uses_the_matching_github_release_asset_digest() {
        let client = FakeHttpClient::create(|request| async move {
            assert_eq!(
                request.uri().path(),
                "/repos/owner/repo/releases/tags/release/2.3.5"
            );
            let release = serde_json::json!({
                "tag_name": "release/2.3.5",
                "prerelease": false,
                "tarball_url": "",
                "zipball_url": "",
                "assets": [
                    {"name": "other.zip", "browser_download_url": ""},
                    {"name": "agent file.zip", "browser_download_url": "", "digest": "sha256:abc"}
                ]
            });
            Ok(Response::new(AsyncBody::from(release.to_string())))
        });
        let digest = github_release_asset_sha256(
            "https://github.com/owner/repo/releases/download/release%2F2.3.5/agent%20file.zip?download=1",
            client,
        )
        .await;
        assert_eq!(digest.as_deref(), Some("abc"));
    }

    #[test]
    fn version_dir_includes_artifact_identity() {
        let directory = |version: &str, sha256: Option<&str>| {
            ArchiveSpec {
                version,
                url: "https://example.com/agent.zip",
                sha256,
                asset: ServerAsset::Archive(AssetKind::Zip),
            }
            .version_dir(Path::new("/cache"))
        };
        let unverified = directory("release/2.3.5", None);
        assert!(
            unverified
                .file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with("_2")),
            "{unverified:?}"
        );
        assert_ne!(unverified, directory("release:2.3.5", None));
        let verified = directory("release/2.3.5", Some(&"a".repeat(64)));
        assert_ne!(unverified, verified);
        assert_eq!(verified, directory("release/2.3.5", Some(&"A".repeat(64))));
        assert_ne!(verified, directory("release/2.3.5", Some(&"b".repeat(64))));
    }

    #[gpui::test]
    async fn reuses_and_leases_existing_acp_installations_offline(executor: BackgroundExecutor) {
        executor.allow_parking();
        let fs = fs::RealFs::new(None, executor.clone());
        let temp_dir = tempfile::tempdir().expect("installation directory");
        let base_dir = temp_dir.path();
        // Pinned literally so that any change to the cache layout fails here rather
        // than silently reinstalling every existing ACP installation.
        let version_dir = base_dir.join("v_1.0.0_92521fc3cbd964bd_9307e6351558c9b6_2");
        std::fs::create_dir(&version_dir).expect("existing installation");
        let archive = ArchiveSpec {
            version: "1.0.0",
            url: "https://github.com/owner/repo/releases/download/v1.0.0/agent.zip",
            sha256: None,
            asset: ServerAsset::Archive(AssetKind::Zip),
        };
        let client = FakeHttpClient::create(|request| async move {
            panic!("unexpected network request: {}", request.uri());
        });
        let installed = archive
            .ensure_installed(base_dir, fs.as_ref(), client, &executor, || {
                panic!("unexpected install on a cache hit")
            })
            .await
            .expect("offline launch");
        assert_eq!(installed.directory, version_dir);
        let lease = installed.lease.expect("lease for cached installation");
        let cloned_lease = lease.clone();
        drop(lease);

        let _leases_lock = lock_installation_leases(fs.as_ref(), base_dir)
            .await
            .expect("lock leases");
        let retire = || retire_if_unleased(fs.as_ref(), &version_dir);
        assert!(retire().await.expect("cleanup while leased").is_none());
        drop(cloned_lease);
        assert!(retire().await.expect("cleanup after exit").is_some());
        assert!(!version_dir.with_added_extension(LEASE_EXTENSION).exists());
    }

    #[gpui::test]
    async fn removes_only_stale_unleased_versions(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        let base_dir = Path::new("/cache");
        // FakeFs increments mtime on each create, so the order here matters.
        fs.insert_tree(
            base_dir,
            serde_json::json!({
                "v_old_1": {},
                "v_old_2": {},
                "v_old_3": {},
                "v_failed_1.2.3.lease": "",
                "retired_v_interrupted": { "agent": "" },
                "v_not_a_dir": "keep me",
                "other": {},
            }),
        )
        .await;
        let current = base_dir.join("v_current");
        fs.create_dir(&current).await.expect("current version");
        fs.create_dir(&base_dir.join("v_newer"))
            .await
            .expect("newer version");
        let old_lease = InstallationLease::acquire(fs.as_ref(), &base_dir.join("v_old_1"))
            .await
            .expect("lease an old version");
        // A failed deletion must not block cleanup of other versions.
        let busy = base_dir.join("retired_v_old_2");
        fs.set_remove_dir_error(&busy, "directory is busy".to_string());
        remove_stale_versions(fs.as_ref(), base_dir, &current)
            .await
            .expect("first cleanup");
        assert!(fs.is_dir(&base_dir.join("v_old_1")).await);
        assert!(fs.is_dir(&busy).await);
        assert!(!fs.is_dir(&base_dir.join("v_old_3")).await);
        assert!(!fs.is_dir(&base_dir.join("retired_v_interrupted")).await);
        assert!(!fs.is_file(&base_dir.join("v_failed_1.2.3.lease")).await);

        drop(old_lease);
        fs.clear_remove_dir_error(busy.clone());
        remove_stale_versions(fs.as_ref(), base_dir, &current)
            .await
            .expect("second cleanup");
        assert!(!fs.is_dir(&base_dir.join("v_old_1")).await);
        assert!(!fs.is_dir(&busy).await);
        assert!(fs.is_dir(&current).await);
        assert!(fs.is_dir(&base_dir.join("v_newer")).await);
        assert!(fs.is_file(&base_dir.join("v_not_a_dir")).await);
        assert!(fs.is_dir(&base_dir.join("other")).await);

        // A version may have finished installing after the lease files were listed.
        let newer_lease = base_dir.join("v_newer.lease");
        fs.insert_file(&newer_lease, Vec::new()).await;
        let _leases_lock = lock_installation_leases(fs.as_ref(), base_dir)
            .await
            .expect("lock leases");
        remove_orphaned_lease(fs.as_ref(), newer_lease.clone())
            .await
            .expect("recheck orphaned lease");
        assert!(fs.is_file(&newer_lease).await);
    }
}
