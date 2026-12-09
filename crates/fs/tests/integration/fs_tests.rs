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

async fn wait_for_watcher_event(
    events: &mut (impl futures::Stream<Item = Vec<PathEvent>> + Unpin),
    executor: &BackgroundExecutor,
    timeout: Duration,
    mut matches: impl FnMut(&PathEvent) -> bool,
) -> bool {
    let found = events
        .any(|batch| futures::future::ready(batch.iter().any(&mut matches)))
        .fuse();
    let timeout = executor.timer(timeout).fuse();
    futures::pin_mut!(found, timeout);
    futures::select_biased! {
        found = found => found,
        _ = timeout => false,
    }
}

async fn recursive_watcher_delivered_path(
    events: &mut (impl futures::Stream<Item = Vec<PathEvent>> + Unpin),
    executor: &BackgroundExecutor,
    path: &Path,
    kind: PathEventKind,
) -> bool {
    wait_for_watcher_event(events, executor, Duration::from_secs(5), |event| {
        event.path == path && event.kind == Some(kind)
    })
    .await
}

#[gpui::test]
async fn test_watcher_diagnostics_do_not_change_event_delivery(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor);
    let root = Path::new(path!("/root"));
    let file = root.join("file");
    fs.create_dir(root).await.unwrap();
    let (mut events, watcher) = fs.watch_events(root, Duration::ZERO).await;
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
    let file = root.join("after-recording");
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
async fn test_watch_recursive_delivers_directory_changes_and_rescans(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/root"));
    let subdirectory = root.join("nested");
    fs.create_dir(&subdirectory).await.unwrap();
    let mut events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();

    let file = subdirectory.join("file");
    fs.write(&file, b"contents").await.unwrap();
    assert!(
        recursive_watcher_delivered_path(&mut events, &executor, &file, PathEventKind::Created)
            .await
    );

    let new_directory = root.join("new-directory");
    fs.create_dir(&new_directory).await.unwrap();
    assert!(
        recursive_watcher_delivered_path(
            &mut events,
            &executor,
            &new_directory,
            PathEventKind::Created,
        )
        .await
    );
    let new_file = new_directory.join("file");
    fs.write(&new_file, b"contents").await.unwrap();
    assert!(
        recursive_watcher_delivered_path(&mut events, &executor, &new_file, PathEventKind::Created)
            .await
    );

    fs.pause_events();
    fs.write(&file, b"updated contents").await.unwrap();
    let missed_file = subdirectory.join("missed");
    fs.write(&missed_file, b"missed").await.unwrap();
    fs.simulate_watcher_overflow(root.parent().unwrap());
    fs.unpause_events_and_flush();
    let timeout = executor.timer(Duration::from_secs(5)).fuse();
    futures::pin_mut!(timeout);
    let mut changed = false;
    let mut created = false;
    while !changed || !created {
        futures::select_biased! {
            batch = events.next().fuse() => {
                let Some(batch) = batch else { break };
                let mut seen = BTreeSet::new();
                for event in &batch {
                    assert!(seen.insert(&event.path), "duplicate path in {batch:?}");
                    match event.kind {
                        Some(PathEventKind::Changed) if event.path == file => changed = true,
                        Some(PathEventKind::Created) if event.path == missed_file => created = true,
                        Some(PathEventKind::Changed)
                            if [root, &subdirectory, &new_directory, &new_file]
                                .contains(&event.path.as_path()) => {}
                        _ => panic!("unexpected event after overflow: {event:?}"),
                    }
                }
            }
            _ = timeout => break,
        }
    }
    assert!(changed, "watch did not recover the missed file edit");
    assert!(created, "watch did not recover the missed file creation");
}

#[gpui::test]
async fn test_watch_recursive_alias_subscriptions_survive_dropping_one(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/root"));
    let alias = Path::new(path!("/alias"));
    fs.create_dir(root).await.unwrap();
    fs.create_symlink(alias, root.to_path_buf()).await.unwrap();
    let mut direct_events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();
    let mut alias_events = fs
        .clone()
        .watch_changes(alias, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();

    let first_file = root.join("first");
    fs.write(&first_file, b"first").await.unwrap();
    for (events, expected) in [
        (&mut direct_events, first_file.clone()),
        (&mut alias_events, alias.join("first")),
    ] {
        assert!(
            recursive_watcher_delivered_path(events, &executor, &expected, PathEventKind::Created)
                .await
        );
    }

    drop(direct_events);
    let second_file = root.join("second");
    fs.write(&second_file, b"second").await.unwrap();
    assert!(
        recursive_watcher_delivered_path(
            &mut alias_events,
            &executor,
            &alias.join("second"),
            PathEventKind::Created,
        )
        .await
    );
}

#[gpui::test]
async fn test_watch_recursive_reports_file_creation_once_per_alias(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    fs.set_case_sensitive(false);
    let root = Path::new(path!("/root"));
    let target = Path::new(path!("/target"));
    fs.create_dir(root).await.unwrap();
    fs.create_dir(&target.join("nested")).await.unwrap();
    fs.create_symlink(&root.join("first"), target.to_path_buf())
        .await
        .unwrap();
    fs.create_symlink(&root.join("second"), target.to_path_buf())
        .await
        .unwrap();
    fs.create_symlink(&target.join("cycle"), target.to_path_buf())
        .await
        .unwrap();
    let mut events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();

    fs.write(&target.join("nested/file"), b"contents")
        .await
        .unwrap();
    let batch = events.next().await.unwrap();
    for alias in ["first", "second"] {
        assert_eq!(
            batch
                .iter()
                .filter(|event| {
                    event.path == root.join(alias).join("nested/file")
                        && event.kind == Some(PathEventKind::Created)
                })
                .count(),
            1
        );
    }
}

#[gpui::test]
async fn test_watch_recursive_does_not_expand_new_or_removed_cycle(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/root"));
    let directory = root.join("nested");
    let link = directory.join("back");
    let file = root.join("file");
    fs.create_dir(&directory).await.unwrap();
    fs.write(&file, b"contents").await.unwrap();
    let mut events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();

    fs.create_symlink(&link, root.to_path_buf()).await.unwrap();
    let created = events.next().await.unwrap();
    assert!(
        created
            .iter()
            .any(|event| event.path == link && event.kind == Some(PathEventKind::Created))
    );
    assert!(
        created
            .iter()
            .all(|event| event.path == link || !event.path.starts_with(&link))
    );

    fs.pause_events();
    fs.write(&file, b"updated contents").await.unwrap();
    fs.simulate_watcher_overflow(root);
    fs.unpause_events_and_flush();
    let rescanned = events.next().await.unwrap();
    assert!(
        rescanned
            .iter()
            .any(|event| event.path == file && event.kind == Some(PathEventKind::Changed))
    );
    let mut seen = BTreeSet::new();
    for event in &rescanned {
        assert!(seen.insert(&event.path), "duplicate path in {rescanned:?}");
        assert!(
            event.kind == Some(PathEventKind::Changed)
                && [root, &directory, &link, &file].contains(&event.path.as_path()),
            "unexpected event after overflow: {event:?}"
        );
    }

    fs.remove_file(&link, RemoveOptions::default())
        .await
        .unwrap();
    let removed = events.next().await.unwrap();
    assert!(
        removed
            .iter()
            .any(|event| event.path == link && event.kind == Some(PathEventKind::Removed))
    );
    assert!(
        removed
            .iter()
            .all(|event| event.path == link || !event.path.starts_with(&link))
    );
}

#[gpui::test]
async fn test_watch_recursive_releases_registration_when_stream_is_dropped(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/root"));
    fs.create_dir(root).await.unwrap();
    let events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();
    assert!(!fs.registered_watch_paths().is_empty());

    drop(events);
    assert!(fs.registered_watch_paths().is_empty());
}

#[gpui::test]
async fn test_watch_recursive_reports_creation_and_missed_deletion_of_an_initially_missing_file(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/root"));
    let file = root.join("Cargo.lock");
    fs.create_dir(root).await.unwrap();
    let mut events = fs
        .clone()
        .watch_changes(&file, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();

    fs.write(&file, b"contents").await.unwrap();
    let batch = events.next().await.unwrap();
    assert!(
        batch
            .iter()
            .any(|event| event.path == file && event.kind == Some(PathEventKind::Created))
    );

    fs.pause_events();
    fs.remove_file(&file, RemoveOptions::default())
        .await
        .unwrap();
    fs.simulate_watcher_overflow(root);
    fs.unpause_events_and_flush();
    let batch = events.next().await.unwrap();
    assert_eq!(
        batch,
        [PathEvent {
            path: file,
            kind: Some(PathEventKind::Removed),
        }]
    );
}

#[gpui::test]
async fn test_watch_recursive_reports_external_file_symlink_changes(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/root"));
    let target = Path::new(path!("/external/file"));
    let link = root.join("link");
    fs.create_dir(root).await.unwrap();
    fs.write(target, b"before").await.unwrap();
    fs.create_symlink(&link, target.to_path_buf())
        .await
        .unwrap();
    let mut events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();

    fs.write(target, b"after").await.unwrap();
    assert!(
        recursive_watcher_delivered_path(&mut events, &executor, &link, PathEventKind::Changed)
            .await
    );
}

#[gpui::test]
async fn test_watch_recursive_recovers_dangling_external_symlink(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/repo"));
    let link = root.join("link");
    let hop = Path::new(path!("/outside/hop"));
    let target = Path::new(path!("/outside/target"));
    fs.create_dir(root).await.unwrap();
    fs.create_dir(Path::new(path!("/outside"))).await.unwrap();
    fs.create_symlink(hop, target.to_path_buf()).await.unwrap();
    fs.create_symlink(&link, hop.to_path_buf()).await.unwrap();

    let mut events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();
    fs.write(target, b"target appeared outside the watched tree")
        .await
        .unwrap();
    assert!(
        recursive_watcher_delivered_path(&mut events, &executor, &link, PathEventKind::Changed)
            .await
    );
}

#[gpui::test]
async fn test_watch_recursive_matches_external_file_targets_on_insensitive_volume(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/repo"));
    let volume = Path::new(path!("/external"));
    let target = volume.join("File");
    let first_alias = root.join("FirstAlias");
    let second_alias = root.join("SecondAlias");
    fs.set_path_case_sensitive(volume, false);
    fs.create_dir(root).await.unwrap();
    fs.write(&target, b"unchanged").await.unwrap();
    for alias in [&first_alias, &second_alias] {
        fs.create_symlink(alias, target.clone()).await.unwrap();
    }
    let mut events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();

    fs.emit_fs_event(path!("/EXTERNAL/fILE"), Some(PathEventKind::Changed));
    let timeout = executor.timer(Duration::from_secs(5)).fuse();
    futures::pin_mut!(timeout);
    let mut batch = futures::select_biased! {
        batch = events.next().fuse() => batch.unwrap(),
        _ = timeout => panic!("case-variant target event did not reach the aliases"),
    };
    batch.sort_unstable();
    assert_eq!(
        batch,
        [
            PathEvent {
                path: first_alias,
                kind: Some(PathEventKind::Changed),
            },
            PathEvent {
                path: second_alias,
                kind: Some(PathEventKind::Changed),
            },
        ]
    );
}

#[gpui::test]
async fn test_watch_recursive_keeps_sensitive_external_file_targets_distinct(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/repo"));
    let volume = Path::new(path!("/external"));
    let upper_alias = root.join("UpperAlias");
    let lower_alias = root.join("LowerAlias");
    fs.set_path_case_sensitive(root, false);
    fs.create_dir(root).await.unwrap();
    for (name, alias) in [("File", &upper_alias), ("file", &lower_alias)] {
        let target = volume.join(name);
        fs.write(&target, b"unchanged").await.unwrap();
        fs.create_symlink(alias, target).await.unwrap();
    }
    let mut events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();

    // The native watch on the target's parent also reports this untracked name.
    fs.emit_fs_event(volume.join("FILE"), Some(PathEventKind::Changed));
    let timeout = executor.timer(Duration::from_secs(5)).fuse();
    futures::pin_mut!(timeout);
    futures::select_biased! {
        batch = events.next().fuse() => panic!("mis-cased sensitive target matched: {batch:?}"),
        _ = timeout => {}
    }

    fs.emit_fs_event(volume.join("file"), Some(PathEventKind::Changed));
    let timeout = executor.timer(Duration::from_secs(5)).fuse();
    futures::pin_mut!(timeout);
    let batch = futures::select_biased! {
        batch = events.next().fuse() => batch.unwrap(),
        _ = timeout => panic!("exact sensitive target did not match"),
    };
    assert_eq!(
        batch
            .into_iter()
            .map(|event| (event.path, event.kind))
            .collect::<Vec<_>>(),
        [(lower_alias, Some(PathEventKind::Changed))]
    );
}

#[gpui::test]
async fn test_watch_recursive_reports_child_changes_when_a_directory_link_is_retargeted(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/root"));
    let link = root.join("link");
    fs.create_dir(root).await.unwrap();
    fs.write(Path::new(path!("/first/file")), b"first")
        .await
        .unwrap();
    fs.write(Path::new(path!("/second/file")), b"second")
        .await
        .unwrap();
    fs.create_symlink(&link, PathBuf::from(path!("/first")))
        .await
        .unwrap();
    let mut events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();

    // Present one retarget notification rather than relying on remove and create coalescing.
    fs.pause_events();
    fs.remove_file(&link, RemoveOptions::default())
        .await
        .unwrap();
    fs.create_symlink(&link, PathBuf::from(path!("/second")))
        .await
        .unwrap();
    fs.clear_buffered_events();
    fs.unpause_events_and_flush();
    fs.emit_fs_event(&link, Some(PathEventKind::Changed));
    assert!(
        recursive_watcher_delivered_path(
            &mut events,
            &executor,
            &link.join("file"),
            PathEventKind::Changed,
        )
        .await
    );
}

#[gpui::test]
async fn test_watch_recursive_file_roots_ignore_sibling_changes(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    let first = Path::new(path!("/root/Cargo.lock"));
    let second = Path::new(path!("/root/relative.lock"));
    fs.write(first, b"first").await.unwrap();
    fs.write(second, b"first").await.unwrap();
    let _first_events = fs
        .clone()
        .watch_changes(first, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();
    let mut second_events = fs
        .clone()
        .watch_changes(second, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();

    fs.pause_events();
    fs.write(first, b"updated").await.unwrap();
    fs.flush_events(1);
    fs.write(second, b"updated").await.unwrap();
    let timeout = executor.timer(Duration::from_secs(5)).fuse();
    futures::pin_mut!(timeout);
    futures::select_biased! {
        batch = second_events.next().fuse() => panic!("unexpected sibling event: {batch:?}"),
        _ = timeout => {}
    }

    fs.unpause_events_and_flush();
    let timeout = executor.timer(Duration::from_secs(5)).fuse();
    futures::pin_mut!(timeout);
    let batch = futures::select_biased! {
        batch = second_events.next().fuse() => batch.unwrap(),
        _ = timeout => panic!("change to {second:?} was not delivered"),
    };
    assert_eq!(
        batch,
        [PathEvent {
            path: second.to_path_buf(),
            kind: Some(PathEventKind::Changed),
        }]
    );
    let timeout = executor.timer(Duration::from_secs(5)).fuse();
    futures::pin_mut!(timeout);
    futures::select_biased! {
        batch = second_events.next().fuse() => panic!("duplicate event: {batch:?}"),
        _ = timeout => {}
    }
}

#[gpui::test]
async fn test_watch_recursive_recovers_replaced_root(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/base/root"));
    fs.write(&root.join("old"), b"old").await.unwrap();
    let mut events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();

    fs.remove_dir(
        Path::new(path!("/base")),
        RemoveOptions {
            recursive: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let batch = events.next().await.unwrap();
    assert!(
        batch
            .iter()
            .any(|event| event.path == root && event.kind == Some(PathEventKind::Removed))
    );

    let new_file = root.join("nested/new");
    fs.write(&new_file, b"new").await.unwrap();
    assert!(
        recursive_watcher_delivered_path(
            &mut events,
            &executor,
            &new_file,
            PathEventKind::Created,
        )
        .await
    );
}

#[gpui::test]
async fn test_watch_recursive_recovers_unreadable_directory_without_stalling_siblings(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor.clone());
    let root = Path::new(path!("/root"));
    let unreadable = root.join("blocked");
    let existing = unreadable.join("existing");
    let missed = unreadable.join("missed");
    let first = root.join("sibling/first");
    let second = root.join("sibling/second");
    fs.write(&existing, b"before").await.unwrap();
    fs.create_dir(first.parent().unwrap()).await.unwrap();
    let mut events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();

    fs.set_directory_readable(&unreadable, false);
    fs.pause_events();
    fs.write(&first, b"first").await.unwrap();
    fs.simulate_watcher_overflow(root);
    fs.unpause_events_and_flush();

    for sibling_file in [&first, &second] {
        if sibling_file == &second {
            let timeout = executor.timer(Duration::from_millis(1500)).fuse();
            futures::pin_mut!(timeout);
            futures::select_biased! {
                batch = events.next().fuse() => panic!("retry published during the read failure: {batch:?}"),
                _ = timeout => {}
            }
            fs.write(&second, b"second").await.unwrap();
        }
        let timeout = executor.timer(Duration::from_secs(5)).fuse();
        futures::pin_mut!(timeout);
        loop {
            futures::select_biased! {
                batch = events.next().fuse() => {
                    let batch = batch.unwrap();
                    assert!(!batch.iter().any(|event| {
                        event.path.starts_with(&unreadable)
                            && event.kind == Some(PathEventKind::Removed)
                    }), "{batch:?}");
                    if batch.iter().any(|event| {
                        event.path == *sibling_file && event.kind == Some(PathEventKind::Created)
                    }) {
                        break;
                    }
                }
                _ = timeout => panic!("sibling change not delivered: {sibling_file:?}"),
            }
        }
    }

    fs.pause_events();
    fs.write(&existing, b"after").await.unwrap();
    fs.write(&missed, b"missed").await.unwrap();
    fs.clear_buffered_events();
    fs.set_directory_readable(&unreadable, true);
    fs.unpause_events_and_flush();

    let timeout = executor.timer(Duration::from_secs(5)).fuse();
    futures::pin_mut!(timeout);
    let mut batch = futures::select_biased! {
        batch = events.next().fuse() => batch.unwrap(),
        _ = timeout => panic!("retry did not publish the changes made without notifications"),
    };
    batch.sort_unstable();
    assert_eq!(
        batch,
        [
            PathEvent {
                path: existing,
                kind: Some(PathEventKind::Changed),
            },
            PathEvent {
                path: missed,
                kind: Some(PathEventKind::Created),
            },
        ]
    );
}

#[gpui::test]
async fn test_watch_recursive_matches_case_insensitive_paths(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    fs.set_case_sensitive(false);
    let root = Path::new(path!("/root"));
    let file = root.join("nested/file");
    fs.write(&file, b"before").await.unwrap();
    let mut events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();

    fs.emit_fs_event(path!("/ROOT/NESTED/FILE"), None);
    let timeout = executor.timer(Duration::from_secs(5)).fuse();
    futures::pin_mut!(timeout);
    let batch = futures::select_biased! {
        batch = events.next().fuse() => batch.expect("watcher should still be active"),
        _ = timeout => panic!("case-variant event did not reach the scanned path"),
    };
    assert_eq!(
        batch,
        [PathEvent {
            path: file,
            kind: Some(PathEventKind::Changed),
        }]
    );
}

#[gpui::test]
async fn test_watch_recursive_ignores_unrelated_sibling_events(executor: BackgroundExecutor) {
    let fs = FakeFs::new(executor.clone());
    fs.set_case_sensitive(false);
    let root = Path::new(path!("/workspace/project"));
    fs.create_dir(root).await.unwrap();
    let mut events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();
    let metadata_calls = fs.metadata_call_count();

    fs.emit_fs_event(
        path!("/workspace/private/file"),
        Some(PathEventKind::Changed),
    );
    let timeout = executor.timer(Duration::from_secs(5)).fuse();
    futures::pin_mut!(timeout);
    futures::select_biased! {
        batch = events.next().fuse() => panic!("unexpected sibling event: {batch:?}"),
        _ = timeout => {}
    }
    assert_eq!(fs.metadata_call_count(), metadata_calls);

    let file = root.join("file");
    fs.write(&file, b"contents").await.unwrap();
    assert!(
        recursive_watcher_delivered_path(&mut events, &executor, &file, PathEventKind::Created)
            .await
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

#[cfg(any(unix, windows))]
#[gpui::test]
async fn test_realfs_metadata_uses_dangling_symlinks_own_identity(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let tempdir = TempDir::new().unwrap();
    let path = tempdir.path();
    let fs = RealFs::new(None, executor);
    let symlink_path = path.join("symlink");
    let target = Path::new("file_a.txt");
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, &symlink_path).unwrap();
    #[cfg(windows)]
    if let Err(error) = std::os::windows::fs::symlink_file(target, &symlink_path) {
        if error.raw_os_error() == Some(1314) {
            eprintln!("skipping symlink metadata check (cannot create symlink: {error})");
            return;
        }
        panic!("could not create {symlink_path:?}: {error}");
    }
    let metadata = fs
        .metadata(&symlink_path)
        .await
        .expect("metadata call succeeds")
        .expect("metadata returned");
    assert!(metadata.is_symlink);
    assert!(!metadata.is_dir);
    assert!(!metadata.is_fifo);
    assert!(!metadata.is_executable);

    let target = path.join(target);
    std::fs::write(&target, b"target").unwrap();
    let target_metadata = fs.metadata(&target).await.unwrap().unwrap();
    assert_ne!(metadata.inode, target_metadata.inode);
    assert_eq!(
        fs.metadata(&symlink_path).await.unwrap().unwrap().inode,
        target_metadata.inode
    );
    std::fs::remove_file(target).unwrap();
    assert_eq!(
        fs.metadata(&symlink_path).await.unwrap().unwrap().inode,
        metadata.inode
    );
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

/// For raw `Fs::watch_events` tests that accept a rescan instead of a concrete event.
async fn watcher_delivered_event(
    events: &mut (impl futures::Stream<Item = Vec<PathEvent>> + Unpin),
    executor: &BackgroundExecutor,
    timeout: Duration,
    path_matches: &(dyn Fn(&Path) -> bool + Send + Sync),
) -> bool {
    wait_for_watcher_event(events, executor, timeout, |event| {
        path_matches(&event.path) || event.kind == Some(PathEventKind::Rescan)
    })
    .await
}

#[cfg(target_os = "linux")]
#[gpui::test]
async fn test_realfs_native_watch_survives_removing_either_directory_spelling(
    executor: BackgroundExecutor,
) {
    executor.allow_parking();
    let fs = RealFs::new(None, executor.clone());
    let directory = TempDir::new().expect("create temporary directory");
    let root = std::fs::canonicalize(directory.path()).expect("resolve temporary directory");
    let real = root.join("real");
    let alias = root.join("alias");
    std::fs::create_dir(&real).expect("create target directory");
    make_dir_symlink(&real, &alias).expect("create directory symlink");
    assert!(!fs.requires_poll_watcher(&root), "test requires inotify");
    let (mut events, watcher) = fs.watch_events(&root, Duration::from_millis(10)).await;
    watcher.add(&real).expect("watch real path");
    watcher.add(&alias).expect("watch alias");
    let recording = fs.record_watcher_diagnostics().expect("record watches");
    let snapshot = recording.snapshot();
    let native = snapshot
        .watchers
        .iter()
        .find(|watcher| watcher.backend == fs_watcher::OsWatcherKind::Native)
        .expect("native watcher");
    assert!(
        native
            .roots
            .iter()
            .any(|watch| watch.path == real.to_string_lossy() && watch.registrations == 2)
    );

    std::fs::write(real.join("both"), b"contents").expect("create file");
    let mut remaining_paths = BTreeSet::from([real.join("both"), alias.join("both")]);
    assert!(
        wait_for_watcher_event(&mut events, &executor, Duration::from_secs(5), |event| {
            remaining_paths.remove(&event.path);
            remaining_paths.is_empty()
        })
        .await,
        "both logical spellings should receive the same physical change"
    );

    watcher.remove(&real).expect("remove real path watch");
    std::fs::write(real.join("only-alias"), b"contents").expect("create file");
    assert!(
        wait_for_watcher_event(&mut events, &executor, Duration::from_secs(5), |event| {
            event.path == alias.join("only-alias")
        })
        .await,
        "alias watch should survive removal of the real path watch"
    );

    watcher.add(&real).expect("watch real path again");
    std::fs::remove_file(&alias).expect("delete symlink");
    watcher.remove(&alias).expect("remove deleted alias watch");
    std::fs::write(real.join("only-real"), b"contents").expect("create file");
    assert!(
        wait_for_watcher_event(&mut events, &executor, Duration::from_secs(5), |event| {
            event.path == real.join("only-real")
        })
        .await,
        "real path watch should survive removal of the deleted alias watch"
    );
}

#[gpui::test]
async fn test_realfs_watch_recursive_delivers_subdirectory_changes(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let fs = RealFs::new(None, executor.clone());
    let directory = TempDir::new().unwrap();
    let root = fs.canonicalize(directory.path()).await.unwrap();
    let root = util::paths::SanitizedPath::new(&root).as_path();
    let subdirectory = root.join("nested");
    std::fs::create_dir(&subdirectory).unwrap();
    let mut events = fs
        .clone()
        .watch_changes(root, WatchScope::Unbounded, Duration::from_millis(10))
        .await
        .unwrap();

    let file = subdirectory.join("file");
    fs.write(&file, b"contents").await.unwrap();
    assert!(
        recursive_watcher_delivered_path(&mut events, &executor, &file, PathEventKind::Created)
            .await,
        "no recursive watcher event for {file:?}"
    );
}

#[cfg(target_os = "linux")]
#[gpui::test]
async fn test_realfs_watch_recursive_recovers_dangling_external_symlink(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let fs = RealFs::new(None, executor.clone());
    let directory = TempDir::new().unwrap();
    let directory_path = fs.canonicalize(directory.path()).await.unwrap();
    let root = directory_path.join("repo");
    let outside = directory_path.join("outside");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&outside).unwrap();
    let link = root.join("link");
    let hop = outside.join("hop");
    let target = outside.join("target");
    std::os::unix::fs::symlink(&target, &hop).unwrap();
    std::os::unix::fs::symlink(&hop, &link).unwrap();
    let mut events = fs
        .clone()
        .watch_changes(&root, WatchScope::Unbounded, Duration::from_millis(10))
        .await
        .unwrap();

    let sibling = root.join("sibling");
    fs.write(&sibling, b"created while the link is dangling")
        .await
        .unwrap();
    assert!(
        recursive_watcher_delivered_path(&mut events, &executor, &sibling, PathEventKind::Created)
            .await,
        "the dangling link blocked events for its sibling"
    );
    fs.write(&sibling, b"changed while the link is still dangling")
        .await
        .unwrap();
    assert!(
        recursive_watcher_delivered_path(&mut events, &executor, &sibling, PathEventKind::Changed)
            .await
    );

    fs.write(&target, b"target appeared").await.unwrap();
    assert!(
        recursive_watcher_delivered_path(&mut events, &executor, &link, PathEventKind::Changed)
            .await,
        "the link did not recover when the target appeared"
    );
    fs.write(&target, b"target was changed").await.unwrap();
    assert!(
        recursive_watcher_delivered_path(&mut events, &executor, &link, PathEventKind::Changed)
            .await,
        "the recovered link did not report changes at its target"
    );
}

#[cfg(any(target_os = "macos", windows))]
#[gpui::test]
async fn test_watch_recursive_keeps_coverage_for_remaining_symlink(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let fs = RealFs::new(None, executor.clone());
    let directory = TempDir::new().unwrap();
    let directory_path = fs.canonicalize(directory.path()).await.unwrap();
    let directory_path = util::paths::SanitizedPath::new(&directory_path).as_path();
    let root = directory_path.join("workspace/project");
    let first_target = directory_path.join("external/first");
    let second_target = directory_path.join("external/nested/second");
    for path in [&root, &first_target, &second_target] {
        std::fs::create_dir_all(path).unwrap();
    }
    let first_link = root.join("first");
    if let Err(error) = make_dir_symlink(&first_target, &first_link) {
        if cfg!(windows) && error.raw_os_error() == Some(1314) {
            return;
        }
        panic!("could not create {first_link:?}: {error}");
    }
    let mut events = fs
        .clone()
        .watch_changes(&root, WatchScope::Unbounded, Duration::from_millis(10))
        .await
        .unwrap();

    let second_link = root.join("second");
    make_dir_symlink(&second_target, &second_link).unwrap();
    assert!(
        recursive_watcher_delivered_path(
            &mut events,
            &executor,
            &second_link,
            PathEventKind::Created
        )
        .await,
        "no creation event for {second_link:?}"
    );
    #[cfg(windows)]
    std::fs::remove_dir(&first_link).unwrap();
    #[cfg(not(windows))]
    std::fs::remove_file(&first_link).unwrap();
    assert!(
        recursive_watcher_delivered_path(
            &mut events,
            &executor,
            &first_link,
            PathEventKind::Removed
        )
        .await,
        "no removal event for {first_link:?}"
    );

    let file = second_target.join("new");
    fs.write(&file, b"contents").await.unwrap();
    let logical_file = second_link.join("new");
    assert!(
        recursive_watcher_delivered_path(
            &mut events,
            &executor,
            &logical_file,
            PathEventKind::Created
        )
        .await,
        "no creation event for {logical_file:?} after the covering watch was removed"
    );
}

#[gpui::test]
async fn test_watch_recursive_resumes_after_parent_directory_is_recreated(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let fs = RealFs::new(None, executor.clone());
    let directory = TempDir::new().unwrap();
    let directory_path = fs.canonicalize(directory.path()).await.unwrap();
    let directory_path = util::paths::SanitizedPath::new(&directory_path).as_path();
    let parent = directory_path.join("parent");
    let root = parent.join("root");
    std::fs::create_dir_all(&root).unwrap();
    let mut events = fs
        .clone()
        .watch_changes(&root, WatchScope::Unbounded, Duration::from_millis(10))
        .await
        .unwrap();

    std::fs::remove_dir_all(&parent).unwrap();
    assert!(
        recursive_watcher_delivered_path(&mut events, &executor, &root, PathEventKind::Removed)
            .await,
        "no removal event for {root:?}"
    );
    std::fs::create_dir_all(&root).unwrap();
    assert!(
        recursive_watcher_delivered_path(&mut events, &executor, &root, PathEventKind::Created)
            .await,
        "no recreation event for {root:?}"
    );

    let file = root.join("new");
    fs.write(&file, b"contents").await.unwrap();
    assert!(
        recursive_watcher_delivered_path(&mut events, &executor, &file, PathEventKind::Created)
            .await,
        "no creation event for {file:?} under the recreated root"
    );
}

#[gpui::test]
async fn test_watch_recursive_reports_file_changes_through_a_symlinked_parent(
    executor: BackgroundExecutor,
) {
    let fs = FakeFs::new(executor.clone());
    fs.set_case_sensitive(false);
    let target = Path::new(path!("/external/target"));
    let alias = Path::new(path!("/workspace/alias"));
    fs.create_dir(alias.parent().unwrap()).await.unwrap();
    fs.write(&target.join("file"), b"before").await.unwrap();
    fs.create_symlink(alias, target.to_path_buf())
        .await
        .unwrap();

    let logical_file = alias.join("file");
    let mut events = fs
        .clone()
        .watch_changes(&logical_file, WatchScope::Unbounded, Duration::ZERO)
        .await
        .unwrap();
    fs.emit_fs_event(target.join("FILE"), Some(PathEventKind::Changed));
    assert!(
        recursive_watcher_delivered_path(
            &mut events,
            &executor,
            &logical_file,
            PathEventKind::Changed
        )
        .await,
        "no change event for {logical_file:?}"
    );
}

#[cfg(unix)]
#[gpui::test]
async fn test_realfs_watch_recursive_starts_with_a_symlink_loop(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let fs = RealFs::new(None, executor.clone());
    let directory = TempDir::new().unwrap();
    std::os::unix::fs::symlink("loop", directory.path().join("loop")).unwrap();

    let events = fs
        .watch_changes(directory.path(), WatchScope::Unbounded, Duration::ZERO)
        .await;
    assert!(events.is_ok());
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
    let (mut events, watcher) = fs.watch_events(&root, Duration::from_millis(10)).await;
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
    let file = root.join("after-recording.txt");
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

/// Raw watches must report changes or a rescan even if the OS reports a
/// different spelling for the watched path. Case and symlink scenarios run
/// only when supported by the test filesystem.
#[gpui::test]
async fn test_realfs_watch_reports_changes_or_rescan_for_aliased_paths(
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

    {
        let real = root.join("ancestor_real");
        let inner = real.join("inner");
        std::fs::create_dir_all(&inner).expect("create symlinked-ancestor target");
        let link = root.join("ancestor_link");
        match make_dir_symlink(&real, &link) {
            Ok(()) => {
                let (events, watcher) = fs.watch_events(&link.join("inner"), latency).await;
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

    {
        let real = root.join("root_real");
        std::fs::create_dir_all(&real).expect("create symlinked-root target");
        let link = root.join("root_link");
        match make_dir_symlink(&real, &link) {
            Ok(()) => {
                let (events, watcher) = fs.watch_events(&link, latency).await;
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

    if case_insensitive {
        let real = root.join("CaseAlpha");
        std::fs::create_dir_all(&real).expect("create wrong-case root");
        let lower = PathBuf::from(real.to_string_lossy().to_lowercase());
        let (events, watcher) = fs.watch_events(&lower, latency).await;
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

    if case_insensitive {
        let real = root.join("CaseBravo").join("Inner");
        std::fs::create_dir_all(&real).expect("create wrong-case nested dir");
        let lower = PathBuf::from(real.to_string_lossy().to_lowercase());
        let (events, watcher) = fs.watch_events(&lower, latency).await;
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

    if case_insensitive {
        let real = root.join("CaseEcho");
        std::fs::create_dir_all(&real).expect("create case-rename dir");
        let (events, watcher) = fs.watch_events(&real, latency).await;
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
async fn test_realfs_watch_reports_changes_or_rescan_under_load(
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

    let (mut events, watcher) = fs.watch_events(root, Duration::from_millis(10)).await;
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
