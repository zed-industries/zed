mod fake_git_repo_tests;

use std::{
    collections::BTreeSet,
    io::Write,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures::{FutureExt, StreamExt};

use fs::*;
use gpui::{BackgroundExecutor, Task, TestAppContext};
use serde_json::json;
use tempfile::TempDir;
use util::path;

#[gpui::test]
async fn test_watcher_diagnostics_do_not_change_event_delivery(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor);
    let root = Path::new(path!("/root"));
    let file = root.join("file");
    fs.create_dir(root).await.unwrap();
    let (mut events, watcher) = fs.watch(root, Duration::ZERO).await;
    let recording = fs.record_watcher_diagnostics().unwrap();
    assert_eq!(
        recording.snapshot().watchers[0].roots[0].path,
        root.to_string_lossy()
    );
    assert!(recording.snapshot().events.is_empty());

    fs.write(&file, b"first").await.unwrap();
    let batch = events.next().await.unwrap();
    assert!(batch.iter().any(|event| event.path == file));
    assert!(recording.snapshot().events.iter().any(|event| {
        event.operation == "event" && event.paths.contains(&file.to_string_lossy().into_owned())
    }));

    fs.simulate_watcher_overflow(root);
    let batch = events.next().await.unwrap();
    assert!(
        batch
            .iter()
            .any(|event| event.kind == Some(PathEventKind::Rescan))
    );
    assert!(recording.snapshot().events.iter().any(|event| event.rescan));

    drop(recording);
    fs.write(&file, b"second").await.unwrap();
    let batch = events.next().await.unwrap();
    assert!(batch.iter().any(|event| event.path == file));
    assert!(
        fs.record_watcher_diagnostics()
            .unwrap()
            .snapshot()
            .events
            .is_empty()
    );
    drop(events);
    drop(watcher);
    assert!(
        fs.record_watcher_diagnostics().unwrap().snapshot().watchers[0]
            .roots
            .is_empty()
    );
}

#[gpui::test]
async fn test_fake_fs(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    fs.insert_tree(
        path!("/root"),
        json!({
            "dir1": {
                "a": "A",
                "b": "B"
            },
            "dir2": {
                "c": "C",
                "dir3": {
                    "d": "D"
                }
            }
        }),
    )
    .await;

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/root/dir1/a")),
            PathBuf::from(path!("/root/dir1/b")),
            PathBuf::from(path!("/root/dir2/c")),
            PathBuf::from(path!("/root/dir2/dir3/d")),
        ]
    );

    fs.create_symlink(path!("/root/dir2/link-to-dir3").as_ref(), "./dir3".into())
        .await
        .unwrap();

    assert_eq!(
        fs.canonicalize(path!("/root/dir2/link-to-dir3").as_ref())
            .await
            .unwrap(),
        PathBuf::from(path!("/root/dir2/dir3")),
    );
    assert_eq!(
        fs.canonicalize(path!("/root/dir2/link-to-dir3/d").as_ref())
            .await
            .unwrap(),
        PathBuf::from(path!("/root/dir2/dir3/d")),
    );
    assert_eq!(
        fs.load(path!("/root/dir2/link-to-dir3/d").as_ref())
            .await
            .unwrap(),
        "D",
    );
}

#[gpui::test]
async fn test_copy_recursive_with_single_file(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    fs.insert_tree(
        path!("/outer"),
        json!({
            "a": "A",
            "b": "B",
            "inner": {}
        }),
    )
    .await;

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/outer/a")),
            PathBuf::from(path!("/outer/b")),
        ]
    );

    let source = Path::new(path!("/outer/a"));
    let target = Path::new(path!("/outer/a copy"));
    copy_recursive(fs.as_ref(), source, target, Default::default())
        .await
        .unwrap();

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/outer/a")),
            PathBuf::from(path!("/outer/a copy")),
            PathBuf::from(path!("/outer/b")),
        ]
    );

    let source = Path::new(path!("/outer/a"));
    let target = Path::new(path!("/outer/inner/a copy"));
    copy_recursive(fs.as_ref(), source, target, Default::default())
        .await
        .unwrap();

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/outer/a")),
            PathBuf::from(path!("/outer/a copy")),
            PathBuf::from(path!("/outer/b")),
            PathBuf::from(path!("/outer/inner/a copy")),
        ]
    );
}

#[gpui::test]
async fn test_copy_recursive_with_single_dir(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    fs.insert_tree(
        path!("/outer"),
        json!({
            "a": "A",
            "empty": {},
            "non-empty": {
                "b": "B",
            }
        }),
    )
    .await;

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/outer/a")),
            PathBuf::from(path!("/outer/non-empty/b")),
        ]
    );
    assert_eq!(
        fs.directories(false),
        vec![
            PathBuf::from(path!("/")),
            PathBuf::from(path!("/outer")),
            PathBuf::from(path!("/outer/empty")),
            PathBuf::from(path!("/outer/non-empty")),
        ]
    );

    let source = Path::new(path!("/outer/empty"));
    let target = Path::new(path!("/outer/empty copy"));
    copy_recursive(fs.as_ref(), source, target, Default::default())
        .await
        .unwrap();

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/outer/a")),
            PathBuf::from(path!("/outer/non-empty/b")),
        ]
    );
    assert_eq!(
        fs.directories(false),
        vec![
            PathBuf::from(path!("/")),
            PathBuf::from(path!("/outer")),
            PathBuf::from(path!("/outer/empty")),
            PathBuf::from(path!("/outer/empty copy")),
            PathBuf::from(path!("/outer/non-empty")),
        ]
    );

    let source = Path::new(path!("/outer/non-empty"));
    let target = Path::new(path!("/outer/non-empty copy"));
    copy_recursive(fs.as_ref(), source, target, Default::default())
        .await
        .unwrap();

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/outer/a")),
            PathBuf::from(path!("/outer/non-empty/b")),
            PathBuf::from(path!("/outer/non-empty copy/b")),
        ]
    );
    assert_eq!(
        fs.directories(false),
        vec![
            PathBuf::from(path!("/")),
            PathBuf::from(path!("/outer")),
            PathBuf::from(path!("/outer/empty")),
            PathBuf::from(path!("/outer/empty copy")),
            PathBuf::from(path!("/outer/non-empty")),
            PathBuf::from(path!("/outer/non-empty copy")),
        ]
    );
}

#[gpui::test]
async fn test_copy_recursive(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    fs.insert_tree(
        path!("/outer"),
        json!({
            "inner1": {
                "a": "A",
                "b": "B",
                "inner3": {
                    "d": "D",
                },
                "inner4": {}
            },
            "inner2": {
                "c": "C",
            }
        }),
    )
    .await;

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/outer/inner1/a")),
            PathBuf::from(path!("/outer/inner1/b")),
            PathBuf::from(path!("/outer/inner2/c")),
            PathBuf::from(path!("/outer/inner1/inner3/d")),
        ]
    );
    assert_eq!(
        fs.directories(false),
        vec![
            PathBuf::from(path!("/")),
            PathBuf::from(path!("/outer")),
            PathBuf::from(path!("/outer/inner1")),
            PathBuf::from(path!("/outer/inner2")),
            PathBuf::from(path!("/outer/inner1/inner3")),
            PathBuf::from(path!("/outer/inner1/inner4")),
        ]
    );

    let source = Path::new(path!("/outer"));
    let target = Path::new(path!("/outer/inner1/outer"));
    copy_recursive(fs.as_ref(), source, target, Default::default())
        .await
        .unwrap();

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/outer/inner1/a")),
            PathBuf::from(path!("/outer/inner1/b")),
            PathBuf::from(path!("/outer/inner2/c")),
            PathBuf::from(path!("/outer/inner1/inner3/d")),
            PathBuf::from(path!("/outer/inner1/outer/inner1/a")),
            PathBuf::from(path!("/outer/inner1/outer/inner1/b")),
            PathBuf::from(path!("/outer/inner1/outer/inner2/c")),
            PathBuf::from(path!("/outer/inner1/outer/inner1/inner3/d")),
        ]
    );
    assert_eq!(
        fs.directories(false),
        vec![
            PathBuf::from(path!("/")),
            PathBuf::from(path!("/outer")),
            PathBuf::from(path!("/outer/inner1")),
            PathBuf::from(path!("/outer/inner2")),
            PathBuf::from(path!("/outer/inner1/inner3")),
            PathBuf::from(path!("/outer/inner1/inner4")),
            PathBuf::from(path!("/outer/inner1/outer")),
            PathBuf::from(path!("/outer/inner1/outer/inner1")),
            PathBuf::from(path!("/outer/inner1/outer/inner2")),
            PathBuf::from(path!("/outer/inner1/outer/inner1/inner3")),
            PathBuf::from(path!("/outer/inner1/outer/inner1/inner4")),
        ]
    );
}

#[gpui::test]
async fn test_copy_recursive_with_overwriting(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    fs.insert_tree(
        path!("/outer"),
        json!({
            "inner1": {
                "a": "A",
                "b": "B",
                "outer": {
                    "inner1": {
                        "a": "B"
                    }
                }
            },
            "inner2": {
                "c": "C",
            }
        }),
    )
    .await;

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/outer/inner1/a")),
            PathBuf::from(path!("/outer/inner1/b")),
            PathBuf::from(path!("/outer/inner2/c")),
            PathBuf::from(path!("/outer/inner1/outer/inner1/a")),
        ]
    );
    assert_eq!(
        fs.load(path!("/outer/inner1/outer/inner1/a").as_ref())
            .await
            .unwrap(),
        "B",
    );

    let source = Path::new(path!("/outer"));
    let target = Path::new(path!("/outer/inner1/outer"));
    copy_recursive(
        fs.as_ref(),
        source,
        target,
        CopyOptions {
            overwrite: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/outer/inner1/a")),
            PathBuf::from(path!("/outer/inner1/b")),
            PathBuf::from(path!("/outer/inner2/c")),
            PathBuf::from(path!("/outer/inner1/outer/inner1/a")),
            PathBuf::from(path!("/outer/inner1/outer/inner1/b")),
            PathBuf::from(path!("/outer/inner1/outer/inner2/c")),
            PathBuf::from(path!("/outer/inner1/outer/inner1/outer/inner1/a")),
        ]
    );
    assert_eq!(
        fs.load(path!("/outer/inner1/outer/inner1/a").as_ref())
            .await
            .unwrap(),
        "A"
    );
}

#[gpui::test]
async fn test_copy_recursive_with_ignoring(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    fs.insert_tree(
        path!("/outer"),
        json!({
            "inner1": {
                "a": "A",
                "b": "B",
                "outer": {
                    "inner1": {
                        "a": "B"
                    }
                }
            },
            "inner2": {
                "c": "C",
            }
        }),
    )
    .await;

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/outer/inner1/a")),
            PathBuf::from(path!("/outer/inner1/b")),
            PathBuf::from(path!("/outer/inner2/c")),
            PathBuf::from(path!("/outer/inner1/outer/inner1/a")),
        ]
    );
    assert_eq!(
        fs.load(path!("/outer/inner1/outer/inner1/a").as_ref())
            .await
            .unwrap(),
        "B",
    );

    let source = Path::new(path!("/outer"));
    let target = Path::new(path!("/outer/inner1/outer"));
    copy_recursive(
        fs.as_ref(),
        source,
        target,
        CopyOptions {
            ignore_if_exists: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/outer/inner1/a")),
            PathBuf::from(path!("/outer/inner1/b")),
            PathBuf::from(path!("/outer/inner2/c")),
            PathBuf::from(path!("/outer/inner1/outer/inner1/a")),
            PathBuf::from(path!("/outer/inner1/outer/inner1/b")),
            PathBuf::from(path!("/outer/inner1/outer/inner2/c")),
            PathBuf::from(path!("/outer/inner1/outer/inner1/outer/inner1/a")),
        ]
    );
    assert_eq!(
        fs.load(path!("/outer/inner1/outer/inner1/a").as_ref())
            .await
            .unwrap(),
        "B"
    );
}

#[gpui::test]
async fn test_realfs_atomic_write(executor: BackgroundExecutor) {
    // With the file handle still open, the file should be replaced
    // https://github.com/zed-industries/zed/issues/30054
    let fs = RealFs::new(None, executor);
    let temp_dir = TempDir::new().unwrap();
    let file_to_be_replaced = temp_dir.path().join("file.txt");
    let mut file = std::fs::File::create_new(&file_to_be_replaced).unwrap();
    file.write_all(b"Hello").unwrap();
    // drop(file);  // We still hold the file handle here
    let content = std::fs::read_to_string(&file_to_be_replaced).unwrap();
    assert_eq!(content, "Hello");
    gpui::block_on(fs.atomic_write(file_to_be_replaced.clone(), "World".into())).unwrap();
    let content = std::fs::read_to_string(&file_to_be_replaced).unwrap();
    assert_eq!(content, "World");
}

#[gpui::test]
async fn test_realfs_atomic_write_non_existing_file(executor: BackgroundExecutor) {
    let fs = RealFs::new(None, executor);
    let temp_dir = TempDir::new().unwrap();
    let file_to_be_replaced = temp_dir.path().join("file.txt");
    gpui::block_on(fs.atomic_write(file_to_be_replaced.clone(), "Hello".into())).unwrap();
    let content = std::fs::read_to_string(&file_to_be_replaced).unwrap();
    assert_eq!(content, "Hello");
}

#[gpui::test]
#[cfg(target_os = "windows")]
async fn test_realfs_canonicalize(executor: BackgroundExecutor) {
    use util::paths::SanitizedPath;

    let fs = RealFs::new(None, executor);
    let temp_dir = TempDir::new().unwrap();
    let file = temp_dir.path().join("test (1).txt");
    let file = SanitizedPath::new(&file);
    std::fs::write(&file, "test").unwrap();

    let canonicalized = fs.canonicalize(file.as_path()).await;
    assert!(canonicalized.is_ok());
}

#[gpui::test]
async fn test_rename(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    fs.insert_tree(
        path!("/root"),
        json!({
            "src": {
                "file_a.txt": "content a",
                "file_b.txt": "content b"
            }
        }),
    )
    .await;

    fs.rename(
        Path::new(path!("/root/src/file_a.txt")),
        Path::new(path!("/root/src/new/renamed_a.txt")),
        RenameOptions {
            create_parents: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Assert that the `file_a.txt` file was being renamed and moved to a
    // different directory that did not exist before.
    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/root/src/file_b.txt")),
            PathBuf::from(path!("/root/src/new/renamed_a.txt")),
        ]
    );

    let result = fs
        .rename(
            Path::new(path!("/root/src/file_b.txt")),
            Path::new(path!("/root/src/old/renamed_b.txt")),
            RenameOptions {
                create_parents: false,
                ..Default::default()
            },
        )
        .await;

    // Assert that the `file_b.txt` file was not renamed nor moved, as
    // `create_parents` was set to `false`.
    // different directory that did not exist before.
    assert!(result.is_err());
    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/root/src/file_b.txt")),
            PathBuf::from(path!("/root/src/new/renamed_a.txt")),
        ]
    );
}

#[gpui::test]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
async fn test_realfs_parallel_rename_without_overwrite_preserves_losing_source(
    executor: BackgroundExecutor,
) {
    let temp_dir = TempDir::new().unwrap();
    let root = temp_dir.path();
    let source_a = root.join("dir_a/shared.txt");
    let source_b = root.join("dir_b/shared.txt");
    let target = root.join("shared.txt");

    std::fs::create_dir_all(source_a.parent().unwrap()).unwrap();
    std::fs::create_dir_all(source_b.parent().unwrap()).unwrap();
    std::fs::write(&source_a, "from a").unwrap();
    std::fs::write(&source_b, "from b").unwrap();

    let fs = RealFs::new(None, executor);
    let (first_result, second_result) = futures::future::join(
        fs.rename(&source_a, &target, RenameOptions::default()),
        fs.rename(&source_b, &target, RenameOptions::default()),
    )
    .await;

    assert_ne!(first_result.is_ok(), second_result.is_ok());
    assert!(target.exists());
    assert_eq!(source_a.exists() as u8 + source_b.exists() as u8, 1);
}

#[gpui::test]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
async fn test_realfs_rename_ignore_if_exists_leaves_source_and_target_unchanged(
    executor: BackgroundExecutor,
) {
    let temp_dir = TempDir::new().unwrap();
    let root = temp_dir.path();
    let source = root.join("source.txt");
    let target = root.join("target.txt");

    std::fs::write(&source, "from source").unwrap();
    std::fs::write(&target, "from target").unwrap();

    let fs = RealFs::new(None, executor);
    let result = fs
        .rename(
            &source,
            &target,
            RenameOptions {
                ignore_if_exists: true,
                ..Default::default()
            },
        )
        .await;

    assert!(result.is_ok());

    assert_eq!(std::fs::read_to_string(&source).unwrap(), "from source");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "from target");
}

#[gpui::test]
async fn test_fake_fs_rename_ignore_if_exists_leaves_source_and_target_unchanged(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            "source.txt": "from source",
            "target.txt": "from target",
        }),
    )
    .await;

    let handle = fs
        .open_handle(Path::new(path!("/root/source.txt")))
        .await
        .unwrap();

    let result = fs
        .rename(
            Path::new(path!("/root/source.txt")),
            Path::new(path!("/root/target.txt")),
            RenameOptions {
                ignore_if_exists: true,
                ..Default::default()
            },
        )
        .await;

    assert!(result.is_ok());

    assert_eq!(
        fs.load(Path::new(path!("/root/source.txt"))).await.unwrap(),
        "from source"
    );
    assert_eq!(
        fs.load(Path::new(path!("/root/target.txt"))).await.unwrap(),
        "from target"
    );

    // A handle held across an ignored rename must keep reporting the path the
    // file is actually at, not the one it never went to.
    assert_eq!(
        handle.current_path(&(fs.clone() as Arc<dyn Fs>)).unwrap(),
        PathBuf::from(path!("/root/source.txt"))
    );
}

#[gpui::test]
async fn test_realfs_open_handle(executor: BackgroundExecutor) {
    let temp_dir = TempDir::new().expect("create a directory to open");
    let root = temp_dir.path();
    let fs: Arc<dyn Fs> = RealFs::new(None, executor);
    let mut open = std::pin::pin!(fs.open_handle(root));

    assert!(futures::poll!(&mut open).is_pending());
    let handle = open.await.expect("open a handle to the directory");
    let current_path = handle
        .current_path(&fs)
        .expect("resolve the directory handle");
    assert_eq!(
        current_path
            .canonicalize()
            .expect("canonicalize the handle path"),
        root.canonicalize()
            .expect("canonicalize the directory path")
    );

    let error = fs
        .open_handle(&root.join("missing"))
        .await
        .expect_err("opening a missing path should fail");
    assert_eq!(
        error
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind),
        Some(std::io::ErrorKind::NotFound)
    );
}

async fn assert_copy_and_remove_semantics(root: &Path, fs: &dyn Fs) {
    let source = root.join("source.txt");
    let target = root.join("target.txt");
    let overwrite = CopyOptions {
        overwrite: true,
        ignore_if_exists: false,
    };

    let target_inode_before = fs.metadata(&target).await.unwrap().unwrap().inode;
    fs.copy_file(&source, &target, overwrite).await.unwrap();
    assert_eq!(fs.load(&target).await.unwrap(), "from source");

    cfg_select! {
        unix => assert_eq!(
            fs.metadata(&target).await.unwrap().unwrap().inode,
            target_inode_before
        ),
        _ => { let _ = target_inode_before; }
    }

    fs.copy_file(&source, &target, CopyOptions::default())
        .await
        .unwrap_err();
    fs.copy_file(
        &source,
        &target,
        CopyOptions {
            overwrite: false,
            ignore_if_exists: true,
        },
    )
    .await
    .unwrap();

    fs.copy_file(&source, &root.join("dir"), overwrite)
        .await
        .unwrap_err();
    assert!(fs.is_dir(&root.join("dir")).await);
}

/// Removing a symlink to a directory removes the link, not the directory.
async fn assert_remove_file_unlinks_symlink(root: &Path, fs: &dyn Fs) {
    let link = root.join("link");
    fs.remove_file(&link, RemoveOptions::default())
        .await
        .unwrap();
    assert!(fs.metadata(&link).await.unwrap().is_none());
    assert!(fs.is_dir(&root.join("dir")).await);
    assert_eq!(
        fs.load(&root.join("dir").join("inner.txt")).await.unwrap(),
        "inner"
    );
}

#[gpui::test]
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
async fn test_realfs_copy_and_remove_semantics(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let executor = cx.executor();
    let temp_dir = TempDir::new().unwrap();
    let root = temp_dir.path();
    std::fs::write(root.join("source.txt"), "from source").unwrap();
    std::fs::write(root.join("target.txt"), "from target").unwrap();
    std::fs::create_dir(root.join("dir")).unwrap();
    std::fs::write(root.join("dir").join("inner.txt"), "inner").unwrap();

    let fs = RealFs::new(None, executor);
    assert_copy_and_remove_semantics(root, fs.as_ref()).await;

    // Creating symlinks requires elevated privileges on Windows, so like the
    // watcher tests above, skip that part when it is not possible.
    match make_dir_symlink(&root.join("dir"), &root.join("link")) {
        Ok(()) => assert_remove_file_unlinks_symlink(root, fs.as_ref()).await,
        Err(error) => eprintln!("skipping symlink removal check (cannot symlink: {error})"),
    }
}

#[gpui::test]
async fn test_fake_fs_copy_and_remove_semantics(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            "source.txt": "from source",
            "target.txt": "from target",
            "dir": { "inner.txt": "inner" },
        }),
    )
    .await;
    fs.insert_symlink(path!("/root/link"), PathBuf::from(path!("/root/dir")))
        .await;

    let root = Path::new(path!("/root"));
    assert_copy_and_remove_semantics(root, fs.as_ref()).await;
    assert_remove_file_unlinks_symlink(root, fs.as_ref()).await;
}

#[gpui::test]
async fn test_realfs_file_locks(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let executor = cx.executor();
    let temp_dir = TempDir::new().unwrap();
    let fs = RealFs::new(None, executor.clone());
    assert_file_lock_semantics(temp_dir.path(), fs, &executor).await;
}

#[gpui::test]
async fn test_fake_fs_file_locks(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/root"));
    fs.create_dir(root).await.unwrap();
    assert_file_lock_semantics(root, fs, &executor).await;
}

#[gpui::test]
async fn test_realfs_lock_waiters_leave_threads_for_file_operations(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let executor = cx.executor();
    let temp_dir = TempDir::new().unwrap();
    let fs: Arc<dyn Fs> = RealFs::new(None, executor.clone());
    let lock_path = temp_dir.path().join("file.lock");

    let exclusive = fs
        .lock_file(&lock_path, FileLockKind::Exclusive)
        .await
        .unwrap();
    // More waiters than there are threads for blocking file operations.
    let waiters = (0..512)
        .map(|_| spawn_lock_file(&fs, &lock_path, FileLockKind::Shared, &executor))
        .collect::<Vec<_>>();
    executor.run_until_parked();

    // The holder of a lock must still be able to use the file system to finish its work.
    fs.create_file(&temp_dir.path().join("file"), CreateOptions::default())
        .await
        .unwrap();
    drop(exclusive);
    futures::future::join_all(waiters).await;
}

fn spawn_lock_file(
    fs: &Arc<dyn Fs>,
    path: &Path,
    kind: FileLockKind,
    executor: &BackgroundExecutor,
) -> Task<FileLock> {
    let fs = fs.clone();
    let path = path.to_owned();
    executor.spawn(async move { fs.lock_file(&path, kind).await.unwrap() })
}

async fn assert_file_lock_semantics(root: &Path, fs: Arc<dyn Fs>, executor: &BackgroundExecutor) {
    let lock_path = root.join("file.lock");

    let shared = fs
        .lock_file(&lock_path, FileLockKind::Shared)
        .await
        .unwrap();
    assert!(fs.is_file(&lock_path).await, "locking creates the file");
    let other_shared = fs
        .try_lock_file(&lock_path, FileLockKind::Shared)
        .await
        .unwrap()
        .expect("shared locks can be held together");
    assert!(
        fs.try_lock_file(&lock_path, FileLockKind::Exclusive)
            .await
            .unwrap()
            .is_none(),
        "an exclusive lock conflicts with a shared one"
    );

    let acquired = Arc::new(AtomicBool::new(false));
    let exclusive = executor.spawn({
        let fs = fs.clone();
        let lock_path = lock_path.clone();
        let acquired = acquired.clone();
        async move {
            let lock = fs
                .lock_file(&lock_path, FileLockKind::Exclusive)
                .await
                .unwrap();
            acquired.store(true, Ordering::SeqCst);
            lock
        }
    });
    drop(shared);
    executor.run_until_parked();
    assert!(
        !acquired.load(Ordering::SeqCst),
        "an exclusive lock waits for every shared lock to be released"
    );
    drop(other_shared);
    let exclusive = exclusive.await;
    assert!(
        fs.try_lock_file(&lock_path, FileLockKind::Shared)
            .await
            .unwrap()
            .is_none(),
        "a shared lock conflicts with an exclusive one"
    );

    let cancelled = spawn_lock_file(&fs, &lock_path, FileLockKind::Exclusive, executor);
    executor.run_until_parked();
    drop(cancelled);
    drop(exclusive);
    assert!(
        fs.try_lock_file(&lock_path, FileLockKind::Exclusive)
            .await
            .unwrap()
            .is_some(),
        "dropping a lock releases it, and a wait that was cancelled doesn't take it"
    );

    // Windows can't always remove or truncate a file that is open, or create symlinks.
    if !fs.is_fake() && cfg!(not(unix)) {
        return;
    }

    let original = fs
        .lock_file(&lock_path, FileLockKind::Exclusive)
        .await
        .unwrap();
    let waiter = spawn_lock_file(&fs, &lock_path, FileLockKind::Exclusive, executor);
    executor.run_until_parked();
    fs.remove_file(&lock_path, RemoveOptions::default())
        .await
        .unwrap();
    drop(original);
    drop(waiter.await);
    assert!(
        !fs.is_file(&lock_path).await,
        "waiting for a lock doesn't recreate a file that was removed"
    );

    let original = fs
        .lock_file(&lock_path, FileLockKind::Exclusive)
        .await
        .unwrap();
    let waiter = spawn_lock_file(&fs, &lock_path, FileLockKind::Exclusive, executor);
    executor.run_until_parked();
    fs.remove_file(&lock_path, RemoveOptions::default())
        .await
        .unwrap();
    let replacement = fs
        .try_lock_file(&lock_path, FileLockKind::Exclusive)
        .await
        .unwrap()
        .expect("a file created in place of a removed one is not locked");
    drop(original);
    // The waiter is granted the lock on the removed file, not on its replacement.
    drop(waiter.await);
    drop(replacement);

    let target_path = root.join("target.lock");
    let link_path = root.join("link.lock");
    fs.create_symlink(&link_path, target_path.clone())
        .await
        .unwrap();
    let _through_link = fs
        .lock_file(&link_path, FileLockKind::Exclusive)
        .await
        .unwrap();
    assert!(
        fs.is_file(&target_path).await,
        "locking a symlink creates its target"
    );
    assert!(
        fs.try_lock_file(&target_path, FileLockKind::Shared)
            .await
            .unwrap()
            .is_none(),
        "a lock taken through a symlink is on its target"
    );

    let links_dir = root.join("links");
    let elsewhere_dir = root.join("elsewhere");
    fs.create_dir(&links_dir).await.unwrap();
    fs.create_dir(&elsewhere_dir.join("subdir")).await.unwrap();
    fs.create_symlink(
        &links_dir.join("dirlink"),
        PathBuf::from("../elsewhere/subdir"),
    )
    .await
    .unwrap();
    fs.create_symlink(
        &links_dir.join("file.lock"),
        PathBuf::from("dirlink/../target.lock"),
    )
    .await
    .unwrap();
    let _through_links = fs
        .lock_file(&links_dir.join("file.lock"), FileLockKind::Exclusive)
        .await
        .unwrap();
    assert!(
        fs.is_file(&elsewhere_dir.join("target.lock")).await,
        "a `..` in a symlink's target applies to the directory the symlinks before it lead to"
    );
    assert!(!fs.is_file(&links_dir.join("target.lock")).await);

    let truncated_path = root.join("truncated.lock");
    let _held = fs
        .lock_file(&truncated_path, FileLockKind::Shared)
        .await
        .unwrap();
    fs.create_file(
        &truncated_path,
        CreateOptions {
            overwrite: true,
            ignore_if_exists: false,
        },
    )
    .await
    .unwrap();
    assert!(
        fs.try_lock_file(&truncated_path, FileLockKind::Exclusive)
            .await
            .unwrap()
            .is_none(),
        "truncating a file doesn't release the locks on it"
    );
}

#[gpui::test]
async fn test_fake_fs_rename_onto_itself_keeps_the_file(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor);
    fs.insert_tree(
        path!("/root"),
        json!({
            "a.txt": "content",
        }),
    )
    .await;

    let path = Path::new(path!("/root/a.txt"));
    let result = fs
        .rename(
            path,
            path,
            RenameOptions {
                overwrite: true,
                ..Default::default()
            },
        )
        .await;

    assert!(result.is_ok());
    assert_eq!(fs.load(path).await.unwrap(), "content");
}

#[gpui::test]
#[cfg(unix)]
async fn test_realfs_executable_metadata(executor: BackgroundExecutor) {
    use std::os::unix::fs::PermissionsExt as _;

    let tempdir = TempDir::new().unwrap();
    let path = tempdir.path();
    let non_executable_path = path.join("non-executable.sh");
    let executable_path = path.join("executable.sh");
    let symlink_path = path.join("executable-symlink.sh");

    std::fs::write(&non_executable_path, "#!/bin/sh\n").unwrap();
    std::fs::write(&executable_path, "#!/bin/sh\n").unwrap();
    let mut permissions = std::fs::metadata(&executable_path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&executable_path, permissions).unwrap();

    let fs = RealFs::new(None, executor);
    gpui::block_on(fs.create_symlink(&symlink_path, PathBuf::from("executable.sh"))).unwrap();

    let non_executable_metadata = fs
        .metadata(&non_executable_path)
        .await
        .expect("metadata call succeeds")
        .expect("metadata returned");
    assert!(!non_executable_metadata.is_executable);

    let executable_metadata = fs
        .metadata(&executable_path)
        .await
        .expect("metadata call succeeds")
        .expect("metadata returned");
    assert!(executable_metadata.is_executable);

    let symlink_metadata = fs
        .metadata(&symlink_path)
        .await
        .expect("metadata call succeeds")
        .expect("metadata returned");
    assert!(symlink_metadata.is_symlink);
    assert!(symlink_metadata.is_executable);
}

#[gpui::test]
#[cfg(unix)]
async fn test_realfs_broken_symlink_metadata(executor: BackgroundExecutor) {
    let tempdir = TempDir::new().unwrap();
    let path = tempdir.path();
    let fs = RealFs::new(None, executor);
    let symlink_path = path.join("symlink");
    gpui::block_on(fs.create_symlink(&symlink_path, PathBuf::from("file_a.txt"))).unwrap();
    let metadata = fs
        .metadata(&symlink_path)
        .await
        .expect("metadata call succeeds")
        .expect("metadata returned");
    assert!(metadata.is_symlink);
    assert!(!metadata.is_dir);
    assert!(!metadata.is_fifo);
    assert!(!metadata.is_executable);
    // don't care about len or mtime on symlinks?
}

#[gpui::test]
#[cfg(unix)]
async fn test_realfs_symlink_loop_metadata(executor: BackgroundExecutor) {
    let tempdir = TempDir::new().unwrap();
    let path = tempdir.path();
    let fs = RealFs::new(None, executor);
    let symlink_path = path.join("symlink");
    gpui::block_on(fs.create_symlink(&symlink_path, PathBuf::from("symlink"))).unwrap();
    let metadata = fs
        .metadata(&symlink_path)
        .await
        .expect("metadata call succeeds")
        .expect("metadata returned");
    assert!(metadata.is_symlink);
    assert!(!metadata.is_dir);
    assert!(!metadata.is_fifo);
    assert!(!metadata.is_executable);
    // don't care about len or mtime on symlinks?
}

#[gpui::test]
async fn test_fake_fs_trash(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    fs.insert_tree(
        path!("/root"),
        json!({
            "src": {
                "file_c.txt": "File C",
                "file_d.txt": "File D"
            },
            "file_a.txt": "File A",
            "file_b.txt": "File B",
        }),
    )
    .await;

    // Trashing a file.
    let path = path!("/root/file_a.txt").as_ref();
    fs.trash(path, Default::default())
        .await
        .expect("should be able to trash {path:?}");

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/root/file_b.txt")),
            PathBuf::from(path!("/root/src/file_c.txt")),
            PathBuf::from(path!("/root/src/file_d.txt"))
        ]
    );

    // Trashing a directory.
    let path = path!("/root/src").as_ref();
    fs.trash(
        path,
        RemoveOptions {
            recursive: true,
            ..Default::default()
        },
    )
    .await
    .expect("should be able to trash {path:?}");

    assert_eq!(fs.files(), vec![PathBuf::from(path!("/root/file_b.txt"))]);
}

#[gpui::test]
async fn test_fake_fs_restore(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    fs.insert_tree(
        path!("/root"),
        json!({
            "src": {
                "file_a.txt": "File A",
                "file_b.txt": "File B",
            },
            "file_c.txt": "File C",
        }),
    )
    .await;

    // Attempt deleting a file, asserting that the filesystem no longer reports
    // it as part of its list of files, restore it and verify that the list of
    // files and trash has been updated accordingly.
    let path = path!("/root/src/file_a.txt").as_ref();
    let trashed_entry = fs.trash(path, Default::default()).await.unwrap();

    assert_eq!(
        fs.original_path_for_trash_id(trashed_entry),
        Some(path.to_path_buf())
    );

    fs.restore(trashed_entry).await.unwrap();
    assert_eq!(fs.original_path_for_trash_id(trashed_entry), None);

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/root/file_c.txt")),
            PathBuf::from(path!("/root/src/file_a.txt")),
            PathBuf::from(path!("/root/src/file_b.txt"))
        ]
    );

    // Deleting and restoring a directory should also remove all of its files
    // but create a single trashed entry, which should be removed after
    // restoration.
    let options = RemoveOptions {
        recursive: true,
        ..Default::default()
    };
    let path = path!("/root/src/").as_ref();
    let trashed_entry = fs.trash(path, options).await.unwrap();

    assert_eq!(fs.files(), vec![PathBuf::from(path!("/root/file_c.txt"))]);

    fs.restore(trashed_entry).await.unwrap();

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/root/file_c.txt")),
            PathBuf::from(path!("/root/src/file_a.txt")),
            PathBuf::from(path!("/root/src/file_b.txt"))
        ]
    );

    // A collision error should be returned in case a file is being restored to
    // a path where a file already exists.
    let path = path!("/root/src/file_a.txt").as_ref();
    let trashed_entry = fs.trash(path, Default::default()).await.unwrap();

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/root/file_c.txt")),
            PathBuf::from(path!("/root/src/file_b.txt"))
        ]
    );

    fs.write(path, "New File A".as_bytes()).await.unwrap();

    assert_eq!(
        fs.files(),
        vec![
            PathBuf::from(path!("/root/file_c.txt")),
            PathBuf::from(path!("/root/src/file_a.txt")),
            PathBuf::from(path!("/root/src/file_b.txt"))
        ]
    );

    let file_contents = fs.files_with_contents(path);
    assert!(fs.restore(trashed_entry).await.is_err());
    assert_eq!(
        file_contents,
        vec![(PathBuf::from(path), b"New File A".to_vec())]
    );

    // A collision error should be returned in case a directory is being
    // restored to a path where a directory already exists.
    let options = RemoveOptions {
        recursive: true,
        ..Default::default()
    };
    let path = path!("/root/src/").as_ref();
    let trashed_entry = fs.trash(path, options).await.unwrap();

    assert_eq!(fs.files(), vec![PathBuf::from(path!("/root/file_c.txt"))]);

    fs.create_dir(path).await.unwrap();

    assert_eq!(fs.files(), vec![PathBuf::from(path!("/root/file_c.txt"))]);

    let result = fs.restore(trashed_entry).await;
    assert!(result.is_err());

    assert_eq!(fs.files(), vec![PathBuf::from(path!("/root/file_c.txt"))]);
}

/// Create a directory symlink (`link` -> `target`) in a cross-platform way.
///
/// Returns `Err` when the platform cannot create symlinks (e.g. Windows without
/// the create-symlink privilege), so callers can skip a scenario gracefully
/// rather than failing the whole test.
fn make_dir_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(target, link)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlinks are not supported on this platform",
        ))
    }
}

/// Waits up to `timeout` for `events` to deliver something that covers the
/// written file: either a path event whose path satisfies `path_matches`, or a
/// `Rescan` (which tells the consumer to re-scan this watcher's whole tree, so
/// it would discover the file anyway). Returns `false` if nothing relevant
/// arrives before the timeout.
async fn watcher_delivered_event(
    events: &mut (impl futures::Stream<Item = Vec<PathEvent>> + Unpin),
    executor: &BackgroundExecutor,
    timeout: Duration,
    path_matches: &(dyn Fn(&Path) -> bool + Send + Sync),
) -> bool {
    let timeout = executor.timer(timeout).fuse();
    futures::pin_mut!(timeout);
    loop {
        futures::select_biased! {
            batch = events.next().fuse() => {
                let Some(batch) = batch else { return false };
                let covered = batch.iter().any(|event| {
                    path_matches(&event.path) || event.kind == Some(PathEventKind::Rescan)
                });
                if covered {
                    return true;
                }
            }
            _ = timeout => return false,
        }
    }
}

async fn watch_directory(
    fs: &dyn Fs,
    path: &Path,
    scope: WatchScope,
) -> futures::stream::BoxStream<'static, Vec<PathEvent>> {
    fs.watch_directory(
        path,
        WatchOptions {
            scope,
            is_excluded: Arc::new(|_| false),
            latency: Duration::from_millis(10),
        },
    )
    .await
    .expect("directory watch should start")
}

fn drain_directory_events(
    executor: &BackgroundExecutor,
    events: &mut futures::stream::BoxStream<'static, Vec<PathEvent>>,
) -> Vec<PathEvent> {
    let mut actual = Vec::new();
    loop {
        executor.run_until_parked();
        match events.next().now_or_never() {
            Some(Some(batch)) => actual.extend(batch),
            Some(None) => panic!("watch ended unexpectedly after {actual:?}"),
            None => return actual,
        }
    }
}

fn assert_directory_events(
    executor: &BackgroundExecutor,
    events: &mut futures::stream::BoxStream<'static, Vec<PathEvent>>,
    expected: &[(PathBuf, PathEventKind)],
) {
    let mut actual = drain_directory_events(executor, events);
    actual.sort();
    let mut expected = expected
        .iter()
        .map(|(path, kind)| PathEvent {
            path: path.clone(),
            kind: Some(*kind),
        })
        .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(actual, expected);
}

#[gpui::test]
async fn test_watch_directory_prunes_exclusions_and_only_follows_an_explicit_symlink_root(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/repo"));
    let target = Path::new(path!("/target"));
    let link = root.join("link");
    fs.insert_tree(
        root,
        json!({"src": {"a": "", "b": "", "c": "", "d": ""}, "excluded": {}}),
    )
    .await;
    fs.insert_tree(target, json!({"src": {}, "excluded": {}}))
        .await;
    fs.insert_symlink(&link, target.to_owned()).await;
    let options = |path: &Path| {
        let excluded = path.join("excluded");
        WatchOptions {
            scope: WatchScope::Unbounded,
            is_excluded: Arc::new(move |path| path.starts_with(&excluded)),
            latency: Duration::ZERO,
        }
    };
    let metadata = fs.metadata_call_count();
    let mut tree = fs
        .watch_directory(root, options(root))
        .await
        .expect("repository exists");
    assert!(fs.metadata_call_count() - metadata <= 2);
    assert_eq!(
        fs.registered_watch_paths(),
        [root.to_owned(), root.join("src")]
    );
    let mut alias = fs
        .watch_directory(&link, options(&link))
        .await
        .expect("the explicit link resolves to a directory");

    fs.insert_file(target.join("src/new"), Vec::new()).await;
    fs.insert_file(link.join("src/a.rs"), Vec::new()).await;
    fs.insert_file(target.join("excluded/hidden"), Vec::new())
        .await;
    fs.insert_file(root.join("excluded/hidden"), Vec::new())
        .await;
    fs.insert_file(root.join("src/a"), Vec::new()).await;
    assert_directory_events(
        &executor,
        &mut tree,
        &[(root.join("src/a"), PathEventKind::Changed)],
    );
    assert_directory_events(
        &executor,
        &mut alias,
        &[
            (link.join("src/new"), PathEventKind::Created),
            (link.join("src/a.rs"), PathEventKind::Created),
        ],
    );
    drop(tree);
    drop(alias);
    executor.run_until_parked();
    assert!(fs.registered_watch_paths().is_empty());
}

#[gpui::test]
async fn test_watch_directory_skips_pending_scans_below_a_new_symlink(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/repo"));
    let sub = root.join("sub");
    let outside = Path::new(path!("/outside"));
    fs.insert_tree(&sub, json!({})).await;
    fs.insert_tree(outside, json!({"b": {"secret": ""}})).await;
    let mut events = watch_directory(fs.as_ref(), root, WatchScope::Unbounded).await;

    fs.pause_events();
    fs.create_dir(&sub.join("b")).await.expect("parent exists");
    fs.rename(&sub, Path::new(path!("/moved")), Default::default())
        .await
        .expect("destination is unused");
    fs.insert_symlink(&sub, outside.to_owned()).await;
    fs.unpause_events_and_flush();

    let changes = drain_directory_events(&executor, &mut events);
    assert!(
        !changes.iter().any(|event| event.path.ends_with("secret")),
        "{changes:?}"
    );
    assert_eq!(fs.registered_watch_paths(), [root.to_owned()]);
}

#[gpui::test]
async fn test_watch_directory_reports_a_file_recreated_with_its_parent_as_changed(
    executor: BackgroundExecutor,
) {
    use PathEventKind::*;
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/repo"));
    let sub = root.join("sub");
    let file = sub.join("a.rs");
    fs.insert_tree(&sub, json!({"a.rs": "old"})).await;
    let mut events = watch_directory(fs.as_ref(), root, WatchScope::Unbounded).await;
    let mut explicit = watch_directory(fs.as_ref(), &sub, WatchScope::Unbounded).await;

    fs.pause_events();
    fs.remove_file(&file, Default::default())
        .await
        .expect("file exists");
    fs.remove_dir(&sub, Default::default())
        .await
        .expect("directory is empty");
    fs.insert_tree(&sub, json!({"a.rs": "new"})).await;
    fs.unpause_events_and_flush();
    let expected = [(sub, Changed), (file, Changed)];
    assert_directory_events(&executor, &mut events, &expected);
    assert_directory_events(&executor, &mut explicit, &expected);
}

#[gpui::test]
async fn test_watch_directory_reports_and_watches_contents_moved_over_an_existing_directory(
    executor: BackgroundExecutor,
) {
    use PathEventKind::*;
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/repo"));
    let sub = root.join("sub");
    let outside = Path::new(path!("/outside"));
    fs.insert_tree(&sub, json!({})).await;
    fs.insert_tree(outside, json!({"b": {"secret": ""}})).await;
    let mut events = watch_directory(fs.as_ref(), root, WatchScope::Unbounded).await;
    let mut explicit = watch_directory(fs.as_ref(), &sub, WatchScope::Unbounded).await;

    fs.rename(
        outside,
        &sub,
        RenameOptions {
            overwrite: true,
            ..Default::default()
        },
    )
    .await
    .expect("destination is an empty directory");
    let nested = sub.join("b");
    let file = nested.join("secret");
    let expected = [(sub, Created), (nested, Created), (file.clone(), Created)];
    assert_directory_events(&executor, &mut events, &expected);
    assert_directory_events(&executor, &mut explicit, &expected);
    fs.insert_file(&file, b"new".to_vec()).await;
    let expected = [(file, Changed)];
    assert_directory_events(&executor, &mut events, &expected);
    assert_directory_events(&executor, &mut explicit, &expected);
}

#[gpui::test]
async fn test_watch_directory_restores_a_nested_watch_after_an_ancestor_overflows(
    executor: BackgroundExecutor,
) {
    use PathEventKind::*;
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/repo"));
    let sub = root.join("sub");
    fs.insert_tree(&sub, json!({})).await;
    let _ancestor = watch_directory(fs.as_ref(), root, WatchScope::CHILDREN).await;
    let mut events = watch_directory(fs.as_ref(), &sub, WatchScope::Unbounded).await;

    fs.pause_events();
    let generated = sub.join("generated");
    fs.create_dir(&generated).await.expect("parent exists");
    fs.simulate_watcher_overflow(root);
    fs.unpause_events_and_flush();
    assert_directory_events(&executor, &mut events, &[(sub, Rescan)]);
    let file = generated.join("a.rs");
    fs.insert_file(&file, Vec::new()).await;
    assert_directory_events(&executor, &mut events, &[(file, Created)]);
}

#[gpui::test]
async fn test_watch_directory_stops_at_the_depth_limit_for_existing_and_incoming_directories(
    executor: BackgroundExecutor,
) {
    use PathEventKind::*;
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/packages"));
    let package = json!({"package.json": "", "src": {"lib": {"file.rs": ""}}});
    fs.insert_tree(root, json!({"a": package, "b": package}))
        .await;
    let staging = Path::new(path!("/staging"));
    fs.insert_tree(staging, package).await;
    let reads = fs.read_dir_call_count();
    let mut events = watch_directory(
        fs.as_ref(),
        root,
        WatchScope::UpTo(2usize.try_into().expect("depth is positive")),
    )
    .await;
    let mut watched = fs.registered_watch_paths();
    watched.sort();
    assert_eq!(watched, [root.to_owned(), root.join("a"), root.join("b")]);
    assert_eq!(fs.read_dir_call_count() - reads, 1);

    let incoming = root.join("c");
    fs.rename(staging, &incoming, Default::default())
        .await
        .expect("package can be moved");
    assert_directory_events(
        &executor,
        &mut events,
        &[
            (incoming.clone(), Created),
            (incoming.join("package.json"), Created),
            (incoming.join("src"), Created),
        ],
    );
    assert_eq!(fs.read_dir_call_count() - reads, 2);
    fs.simulate_watcher_overflow(root);
    assert_directory_events(&executor, &mut events, &[(root.to_owned(), Rescan)]);
    let mut watched = fs.registered_watch_paths();
    watched.sort();
    assert_eq!(
        watched,
        [
            root.to_owned(),
            root.join("a"),
            root.join("b"),
            incoming.clone()
        ]
    );
    let manifest = incoming.join("package.json");
    fs.insert_file(&manifest, Vec::new()).await;
    fs.insert_file(incoming.join("src/lib/file.rs"), Vec::new())
        .await;
    assert_directory_events(&executor, &mut events, &[(manifest, Changed)]);
}

#[gpui::test]
async fn test_watch_directory_rebinds_explicit_descendants_when_an_ancestor_moves(
    executor: BackgroundExecutor,
) {
    use PathEventKind::*;
    for (watched, case_sensitive) in [
        (None, true),
        (Some(path!("/repo")), true),
        (Some(path!("/repo")), false),
        (Some(path!("/repo/pkg")), true),
    ] {
        let fs = FakeFs::new(executor.clone());
        fs.set_case_sensitive(case_sensitive);
        let parent = Path::new(path!("/repo/pkg"));
        let root = parent.join("out");
        fs.create_dir(&root).await.expect("fixture is writable");
        let ancestor = if let Some(watched) = watched {
            Some(watch_directory(fs.as_ref(), Path::new(watched), WatchScope::CHILDREN).await)
        } else {
            None
        };
        let mut events = watch_directory(fs.as_ref(), &root, WatchScope::Unbounded).await;

        fs.rename(parent, Path::new(path!("/repo/moved")), Default::default())
            .await
            .expect("package can be moved");
        assert_directory_events(&executor, &mut events, &[(root.clone(), Removed)]);
        drop(ancestor);
        fs.create_dir(&root)
            .await
            .expect("output directory can be recreated");
        assert_directory_events(&executor, &mut events, &[(root.clone(), Created)]);
        let file = root.join("new.rs");
        fs.insert_file(&file, Vec::new()).await;
        assert_directory_events(&executor, &mut events, &[(file, Created)]);
    }
}

#[gpui::test]
async fn test_watch_directory_catches_up_new_subtrees_and_restores_coverage_after_overflow(
    executor: BackgroundExecutor,
) {
    use PathEventKind::*;
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/repo"));
    fs.insert_tree(root, json!({})).await;
    let mut events = watch_directory(fs.as_ref(), root, WatchScope::Unbounded).await;
    let new = root.join("new");
    let file = new.join("file");
    fs.create_file_before_next_watch_add(&new, &file);
    fs.create_dir(&new).await.expect("parent exists");
    assert_directory_events(
        &executor,
        &mut events,
        &[(new.clone(), Created), (file, Created)],
    );

    fs.pause_events();
    let nested = new.join("nested");
    fs.create_dir(&nested).await.expect("parent exists");
    fs.simulate_watcher_overflow(&new);
    let sibling = root.join("sibling");
    let moved = sibling.join("file");
    fs.create_dir(&sibling).await.expect("parent exists");
    fs.insert_file(&moved, Vec::new()).await;
    let previous_calls = fs.watch_calls().len();
    let during_rebind = sibling.join("during-rebind");
    fs.create_file_before_next_watch_add(root, &during_rebind);
    fs.unpause_events_and_flush();
    assert_directory_events(
        &executor,
        &mut events,
        &[
            (new.clone(), Rescan),
            (sibling.clone(), Created),
            (moved, Created),
            (during_rebind, Created),
        ],
    );
    let restored = fs
        .watch_calls()
        .into_iter()
        .skip(previous_calls)
        .filter(|path| path == &new || path == &sibling)
        .collect::<Vec<_>>();
    assert_eq!(restored, [new.clone(), sibling.clone()]);
    let file = nested.join("file");
    fs.insert_file(&file, Vec::new()).await;
    assert_directory_events(&executor, &mut events, &[(file, Created)]);
    fs.rename(&new, Path::new(path!("/moved")), Default::default())
        .await
        .expect("destination is outside the watch");
    assert_directory_events(&executor, &mut events, &[(new, Removed)]);
    assert_eq!(fs.registered_watch_paths(), [root.to_owned(), sibling]);
}

#[gpui::test]
async fn test_watch_directory_resumes_a_missing_shallow_root_without_reporting_descendants(
    executor: BackgroundExecutor,
) {
    use PathEventKind::*;
    let fs = FakeFs::new(executor.clone());
    let repo = Path::new(path!("/repo"));
    let parent = repo.join("pkg");
    let root = Path::new(path!("/repo/pkg/build"));
    fs.insert_tree(repo, json!({})).await;
    let mut events = watch_directory(fs.as_ref(), root, WatchScope::CHILDREN).await;
    executor.run_until_parked();
    let calls = fs.watch_calls();
    executor.advance_clock(fs_watcher::poll_interval() * 3);
    assert_eq!(fs.watch_calls(), calls);
    fs.create_dir(&parent).await.expect("parent can be created");
    executor.run_until_parked();
    assert_eq!(fs.registered_watch_paths(), std::slice::from_ref(&parent));
    fs.remove_dir(&parent, Default::default())
        .await
        .expect("parent is empty");
    executor.run_until_parked();
    assert_eq!(fs.registered_watch_paths(), [repo.to_owned()]);
    for overflow in [false, true] {
        fs.create_dir(root).await.expect("parent exists");
        assert_directory_events(&executor, &mut events, &[(root.to_owned(), Created)]);
        let nested = root.join("nested");
        fs.create_dir(&nested).await.expect("parent exists");
        fs.insert_file(nested.join("hidden"), Vec::new()).await;
        let file = root.join("file");
        fs.insert_file(&file, Vec::new()).await;
        assert_directory_events(
            &executor,
            &mut events,
            &[(nested, Created), (file, Created)],
        );
        fs.pause_events();
        fs.remove_dir(
            root,
            RemoveOptions {
                recursive: true,
                ..Default::default()
            },
        )
        .await
        .expect("root exists");
        if overflow {
            fs.simulate_watcher_overflow(root);
        }
        fs.unpause_events_and_flush();
        let kind = if overflow { Rescan } else { Removed };
        assert_directory_events(&executor, &mut events, &[(root.to_owned(), kind)]);
        assert_eq!(fs.registered_watch_paths(), std::slice::from_ref(&parent));
    }
    drop(events);
    executor.run_until_parked();
    assert!(fs.registered_watch_paths().is_empty());
}

async fn expect_directory_events(
    events: &mut (impl futures::Stream<Item = Vec<PathEvent>> + Unpin),
    executor: &BackgroundExecutor,
    expected: &[(&Path, PathEventKind)],
) {
    let timeout = executor.timer(Duration::from_secs(5)).fuse();
    futures::pin_mut!(timeout);
    let mut received = Vec::new();
    loop {
        futures::select_biased! {
            _ = timeout => panic!("timed out waiting for {expected:?}; received {received:?}"),
            batch = events.next().fuse() => {
                let Some(batch) = batch else {
                    panic!("stream closed while waiting for {expected:?}; received {received:?}");
                };
                received.extend(batch);
                if expected.iter().all(|&(path, kind)| {
                    received.iter().any(|event| event.path == path && event.kind == Some(kind))
                }) {
                    return;
                }
            }
        }
    }
}

#[gpui::test]
async fn test_realfs_watch_directory_reports_files_in_a_directory_moved_into_the_tree(
    executor: BackgroundExecutor,
) {
    executor.allow_parking();
    let fs = RealFs::new(None, executor.clone());
    let temp = TempDir::new().expect("test needs a temporary directory");
    let root = temp.path().join("watched");
    let staging = temp.path().join("staging");
    std::fs::create_dir(&root).expect("temporary directory is writable");
    std::fs::create_dir_all(staging.join("src/deep")).expect("staging tree can be created");
    std::fs::write(staging.join("src/deep/hidden.rs"), "hidden").expect("staging tree is writable");
    std::fs::write(staging.join("src/new.rs"), "first").expect("staging tree is writable");
    let events = watch_directory(
        fs.as_ref(),
        &root,
        WatchScope::UpTo(3usize.try_into().expect("depth is positive")),
    )
    .await;
    let incoming = root.join("incoming");
    let mut events = events.inspect(move |batch| {
        assert!(batch.iter().all(|event| {
            event
                .path
                .strip_prefix(&root)
                .is_ok_and(|path| path.components().count() <= 3)
        }));
    });
    std::fs::rename(staging, &incoming).expect("directories are on the same volume");
    expect_directory_events(
        &mut events,
        &executor,
        &[(&incoming.join("src/new.rs"), PathEventKind::Created)],
    )
    .await;
}

#[gpui::test]
async fn test_realfs_watch_directory_reports_nested_renames_and_survives_directory_recreation(
    executor: BackgroundExecutor,
) {
    use PathEventKind::{Created, Removed};

    executor.allow_parking();
    let fs = RealFs::new(None, executor.clone());
    let directory = TempDir::new().expect("test needs a temporary directory");
    let root = directory.path();
    let nested = root.join("src").join("nested");
    std::fs::create_dir_all(&nested).expect("nested directory must exist before registration");
    let mut events = watch_directory(fs.as_ref(), root, WatchScope::Unbounded).await;

    let file = nested.join("before.rs");
    std::fs::write(&file, "first").expect("nested directory should be writable");
    expect_directory_events(&mut events, &executor, &[(&file, Created)]).await;

    let renamed = nested.join("after.rs");
    std::fs::rename(&file, &renamed).expect("destination does not exist");
    expect_directory_events(
        &mut events,
        &executor,
        &[(&file, Removed), (&renamed, Created)],
    )
    .await;

    std::fs::remove_dir_all(&nested).expect("nested directory should be removable");
    expect_directory_events(&mut events, &executor, &[(&nested, Removed)]).await;

    std::fs::create_dir(&nested).expect("parent directory still exists");
    expect_directory_events(&mut events, &executor, &[(&nested, Created)]).await;
    let replacement = nested.join("new.rs");
    std::fs::write(&replacement, "second").expect("recreated directory should be writable");
    expect_directory_events(&mut events, &executor, &[(&replacement, Created)]).await;
}

#[gpui::test]
async fn test_realfs_watcher_diagnostics(executor: BackgroundExecutor, cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let fs = RealFs::new(None, executor.clone());
    let directory = TempDir::new().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    // Windows canonicalization adds a verbatim prefix that watcher paths omit.
    let root = util::paths::SanitizedPath::new(&root)
        .as_path()
        .to_path_buf();
    let recording = fs.record_watcher_diagnostics().unwrap();
    let (mut events, watcher) = fs.watch(&root, Duration::from_millis(10)).await;
    let file = root.join("watcher-diagnostics.txt");
    fs.write(&file, b"first").await.unwrap();
    assert!(
        watcher_delivered_event(&mut events, &executor, Duration::from_secs(5), &|path| {
            path == file
        })
        .await,
        "no watcher event matched {file:?}: {:#?}",
        recording.snapshot()
    );
    let snapshot = recording.snapshot();
    assert!(
        snapshot
            .events
            .iter()
            .any(|event| event.operation == "watch")
    );
    assert!(snapshot.events.iter().any(|event| {
        event.operation == "event"
            && (event.rescan || event.paths.contains(&file.to_string_lossy().into_owned()))
    }));
    assert!(snapshot.watchers.iter().any(|watcher| {
        watcher
            .roots
            .iter()
            .any(|entry| entry.path == root.to_string_lossy())
    }));
    serde_json::to_string_pretty(&snapshot).unwrap();

    drop(recording);
    fs.write(&file, b"second").await.unwrap();
    assert!(
        watcher_delivered_event(&mut events, &executor, Duration::from_secs(5), &|path| {
            path == file
        })
        .await
    );
    drop(events);
    drop(watcher);
}

/// Exercises a spread of real watchers whose registered watch path is spelled
/// differently from the path the OS reports events under. Each scenario watches
/// some directory and then mutates the on-disk file; a correct watcher must
/// deliver an event (or a rescan) for every scenario.
///
/// This asserts the residual path-aliasing bugs that real-casing the watch root
/// at add-time does NOT fix. The headline failure is `symlink_ancestor`:
/// watching a path that traverses a symlinked ancestor. On macOS FSEvents
/// reports events under the resolved real path, which no longer has the
/// symlinked prefix the watch root was registered with, so the events are
/// filtered out and never delivered.
///
/// Platform notes (the test runs everywhere but scenarios self-skip when they
/// cannot apply):
/// - Case scenarios require a case-insensitive filesystem (macOS/Windows
///   default; case-sensitive Linux/APFS skip them).
/// - Symlink scenarios require symlink creation (skipped on Windows without the
///   privilege).
/// - `symlink_ancestor` fails on macOS (FSEvents canonicalizes) but is expected
///   to pass on Linux (notify reconstructs paths from the watch path you pass),
///   which is itself a useful demonstration that this is an FSEvents-specific
///   bug.
#[gpui::test]
async fn test_realfs_watch_aliased_watch_paths_deliver_events(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();

    let fs = RealFs::new(None, executor.clone());
    let temp_dir = TempDir::new().expect("create temp dir");
    let root = temp_dir.path().to_path_buf();
    let latency = Duration::from_millis(10);

    // Probe the real filesystem for case sensitivity rather than guessing from
    // the platform.
    std::fs::create_dir_all(root.join("CaseProbe")).expect("create case probe dir");
    let case_insensitive = root.join("caseprobe").exists();
    eprintln!("filesystem is case-insensitive: {case_insensitive}");

    struct Scenario {
        name: &'static str,
        events: Pin<Box<dyn Send + futures::Stream<Item = Vec<PathEvent>>>>,
        _watcher: Arc<dyn Watcher>,
        path_matches: Box<dyn Fn(&Path) -> bool + Send + Sync>,
        action: Option<Box<dyn FnOnce() + Send>>,
    }

    let mut scenarios: Vec<Scenario> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();

    // --- Headline residual bug: watch path traverses a symlinked ancestor. ---
    {
        let real = root.join("ancestor_real");
        let inner = real.join("inner");
        std::fs::create_dir_all(&inner).expect("create symlinked-ancestor target");
        let link = root.join("ancestor_link");
        match make_dir_symlink(&real, &link) {
            Ok(()) => {
                let (events, watcher) = fs.watch(&link.join("inner"), latency).await;
                let file = inner.join("symlink_ancestor.txt");
                scenarios.push(Scenario {
                    name: "symlink_ancestor",
                    events,
                    _watcher: watcher,
                    path_matches: Box::new(|path| {
                        path.ends_with(Path::new("inner/symlink_ancestor.txt"))
                    }),
                    action: Some(Box::new(move || {
                        std::fs::write(&file, b"x").expect("write symlink-ancestor file");
                    })),
                });
            }
            Err(error) => skipped.push(format!("symlink_ancestor (cannot symlink: {error})")),
        }
    }

    // --- Control: watching a symlinked root IS handled (RealFs::watch follows
    //     the root symlink and also watches the target). ---
    {
        let real = root.join("root_real");
        std::fs::create_dir_all(&real).expect("create symlinked-root target");
        let link = root.join("root_link");
        match make_dir_symlink(&real, &link) {
            Ok(()) => {
                let (events, watcher) = fs.watch(&link, latency).await;
                let file = real.join("symlink_root.txt");
                scenarios.push(Scenario {
                    name: "symlink_root",
                    events,
                    _watcher: watcher,
                    path_matches: Box::new(|path| path.ends_with(Path::new("symlink_root.txt"))),
                    action: Some(Box::new(move || {
                        std::fs::write(&file, b"x").expect("write symlink-root file");
                    })),
                });
            }
            Err(error) => skipped.push(format!("symlink_root (cannot symlink: {error})")),
        }
    }

    // --- Control: wrong-case watch root (the originally-reported bug, which the
    //     real-casing fix already addresses). ---
    if case_insensitive {
        let real = root.join("CaseAlpha");
        std::fs::create_dir_all(&real).expect("create wrong-case root");
        let lower = PathBuf::from(real.to_string_lossy().to_lowercase());
        let (events, watcher) = fs.watch(&lower, latency).await;
        let file = real.join("alpha.txt");
        scenarios.push(Scenario {
            name: "wrong_case_root",
            events,
            _watcher: watcher,
            path_matches: Box::new(|path| path.ends_with(Path::new("alpha.txt"))),
            action: Some(Box::new(move || {
                std::fs::write(&file, b"x").expect("write wrong-case-root file");
            })),
        });
    } else {
        skipped.push("wrong_case_root (case-sensitive fs)".to_owned());
    }

    // --- Control: wrong-case nested watch path. ---
    if case_insensitive {
        let real = root.join("CaseBravo").join("Inner");
        std::fs::create_dir_all(&real).expect("create wrong-case nested dir");
        let lower = PathBuf::from(real.to_string_lossy().to_lowercase());
        let (events, watcher) = fs.watch(&lower, latency).await;
        let file = real.join("bravo.txt");
        scenarios.push(Scenario {
            name: "nested_wrong_case",
            events,
            _watcher: watcher,
            path_matches: Box::new(|path| path.ends_with(Path::new("bravo.txt"))),
            action: Some(Box::new(move || {
                std::fs::write(&file, b"x").expect("write nested-wrong-case file");
            })),
        });
    } else {
        skipped.push("nested_wrong_case (case-sensitive fs)".to_owned());
    }

    // --- Residual bug: the watched root is renamed to a different casing after
    //     the watch is established, so later events arrive under a spelling the
    //     registered (old-case) root no longer matches. ---
    if case_insensitive {
        let real = root.join("CaseEcho");
        std::fs::create_dir_all(&real).expect("create case-rename dir");
        let (events, watcher) = fs.watch(&real, latency).await;
        let renamed = root.join("CASEECHO");
        let file = renamed.join("echo.txt");
        scenarios.push(Scenario {
            name: "case_rename_root",
            events,
            _watcher: watcher,
            path_matches: Box::new(|path| path.ends_with(Path::new("echo.txt"))),
            action: Some(Box::new(move || {
                std::fs::rename(&real, &renamed).expect("case-only rename of watched root");
                std::fs::write(&file, b"x").expect("write case-rename file");
            })),
        });
    } else {
        skipped.push("case_rename_root (case-sensitive fs)".to_owned());
    }

    // Let every watch settle before mutating, then perform all mutations.
    executor.timer(Duration::from_millis(250)).await;
    for scenario in &mut scenarios {
        if let Some(action) = scenario.action.take() {
            action();
        }
    }

    let mut failures = Vec::new();
    for scenario in &mut scenarios {
        let delivered = watcher_delivered_event(
            &mut scenario.events,
            &executor,
            Duration::from_secs(3),
            scenario.path_matches.as_ref(),
        )
        .await;
        eprintln!("scenario {}: delivered={delivered}", scenario.name);
        if !delivered {
            failures.push(scenario.name);
        }
    }

    for name in &skipped {
        eprintln!("scenario skipped: {name}");
    }

    assert!(
        failures.is_empty(),
        "watchers failed to deliver events for {failures:?} (skipped: {skipped:?})"
    );
}

#[gpui::test]
#[ignore = "stress test; run explicitly when needed"]
async fn test_realfs_watch_stress_reports_missed_paths(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    const FILE_COUNT: usize = 32000;
    cx.executor().allow_parking();

    let fs = RealFs::new(None, executor.clone());
    let temp_dir = TempDir::new().expect("create temp dir");
    let root = temp_dir.path();

    let mut file_paths = Vec::with_capacity(FILE_COUNT);
    let mut expected_paths = BTreeSet::new();

    for index in 0..FILE_COUNT {
        let dir_path = root.join(format!("dir-{index:04}"));
        let file_path = dir_path.join("file.txt");
        fs.create_dir(&dir_path).await.expect("create watched dir");
        fs.write(&file_path, b"before")
            .await
            .expect("create initial file");
        expected_paths.insert(file_path.clone());
        file_paths.push(file_path);
    }

    let (mut events, watcher) = fs.watch(root, Duration::from_millis(10)).await;
    let _watcher = watcher;

    for file_path in &expected_paths {
        _watcher
            .add(file_path.parent().expect("file has parent"))
            .expect("add explicit directory watch");
    }

    for (index, file_path) in file_paths.iter().enumerate() {
        let content = format!("after-{index}");
        fs.write(file_path, content.as_bytes())
            .await
            .expect("modify watched file");
    }

    let mut changed_paths = BTreeSet::new();
    let mut rescan_count: u32 = 0;
    let timeout = executor.timer(Duration::from_secs(10)).fuse();

    futures::pin_mut!(timeout);

    let mut ticks = 0;
    while ticks < 1000 {
        if let Some(batch) = events.next().fuse().now_or_never().flatten() {
            for event in batch {
                if event.kind == Some(PathEventKind::Rescan) {
                    rescan_count += 1;
                }
                if expected_paths.contains(&event.path) {
                    changed_paths.insert(event.path);
                }
            }
            if changed_paths.len() == expected_paths.len() {
                break;
            }
            ticks = 0;
        } else {
            ticks += 1;
            executor.timer(Duration::from_millis(10)).await;
        }
    }

    let missed_paths: BTreeSet<_> = expected_paths.difference(&changed_paths).cloned().collect();

    eprintln!(
        "realfs watch stress: expected={}, observed={}, missed={}, rescan={}",
        expected_paths.len(),
        changed_paths.len(),
        missed_paths.len(),
        rescan_count
    );

    assert!(
        missed_paths.is_empty() || rescan_count > 0,
        "missed {} paths without rescan being reported",
        missed_paths.len()
    );
}

#[gpui::test]
async fn restore_can_be_retried_after_collision(cx: &mut TestAppContext) {
    let fs = FakeFs::new(cx.background_executor.clone());
    let path = path!("/root/a.txt");
    let remove_options = RemoveOptions::default();
    fs.insert_tree(path!("/root"), json!({ "a.txt": "original"}))
        .await;

    // We'll first trash the `a.txt` file so we can hold onto its `TrashId`,
    // allowing us to later attempt restoring it again, ensuring that it didn't
    // get removed from the trash state, even if restoring failed.
    let trash_id = fs.trash(path.as_ref(), remove_options).await.unwrap();

    fs.insert_file(path, "conflicting".into()).await;
    let err = fs.restore(trash_id).await.unwrap_err();
    assert!(matches!(err, TrashRestoreError::Collision { .. }));

    fs.remove_file(path.as_ref(), remove_options).await.unwrap();
    let restored_path = fs.restore(trash_id).await.unwrap();
    assert_eq!(fs.load(restored_path.as_path()).await.unwrap(), "original");

    assert!(matches!(
        fs.restore(trash_id).await.unwrap_err(),
        TrashRestoreError::AlreadyRestored
    ));
}
