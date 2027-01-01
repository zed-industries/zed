use collections::BTreeMap;
use fs::{Fs, fs_watcher::poll_interval};
use futures::{
    FutureExt as _, StreamExt as _,
    channel::mpsc,
    future::{self, FusedFuture as _},
};
use gpui::{BackgroundExecutor, Task};
use paths::EDITORCONFIG_NAME;
use std::{io, path::Path, sync::Arc};
use util::{ResultExt, rel_path::RelPath};

pub(super) struct EditorconfigWatcher {
    requests: mpsc::UnboundedSender<BTreeMap<Arc<RelPath>, bool>>,
    _task: Task<()>,
}

pub(super) struct Update {
    pub directory: Arc<RelPath>,
    pub present: bool,
    // `None` preserves settings on read errors. `Some(None)` clears them.
    pub content: Option<Option<String>>,
}

#[derive(Default)]
struct FileState {
    present: bool,
    delivered: Option<Option<String>>,
    last_error: Option<String>,
}

impl FileState {
    async fn read(
        &mut self,
        fs: &dyn Fs,
        root: &Path,
        directory: &Arc<RelPath>,
        external: bool,
    ) -> Option<Update> {
        // Read the original path each time so package installs can retarget the chain.
        let path = root.join(directory.as_std_path()).join(EDITORCONFIG_NAME);
        // Opening a pipe or device as a config can block a background thread.
        let (present, result) = if fs.is_file(&path).await {
            (
                true,
                fs.load(&path)
                    .await
                    .map(|text| (!text.is_empty()).then_some(text)),
            )
        } else {
            // A dangling link still enables parent discovery. Full metadata can
            // fail on Windows or log a warning on every poll for a symlink loop.
            match fs.is_symlink(&path).await {
                Ok(true) => (true, fs.canonicalize(&path).await.map(|_| None)),
                Ok(false) => (false, Ok(None)),
                Err(error) => (false, Err(error)),
            }
        };
        let result = result.or_else(|error| {
            let kind = error.downcast_ref::<io::Error>().map(io::Error::kind);
            match kind {
                Some(io::ErrorKind::NotADirectory | io::ErrorKind::NotFound) => Ok(None),
                _ => Err(format!("loading EditorConfig {path:?}: {error:#}")),
            }
        });
        let mut changed = !external && present && !self.present;
        self.present = present;
        let error = result.as_ref().err();
        if self.last_error.as_ref() != error {
            if let Some(error) = error {
                log::error!("{error}");
            }
            self.last_error = error.cloned();
            changed = true;
        }
        let content = result
            .ok()
            .filter(|text| self.delivered.as_ref() != Some(text));
        if content.is_some() {
            self.delivered = content.clone();
        } else if !changed {
            return None;
        }
        Some(Update {
            directory: directory.clone(),
            present,
            content,
        })
    }
}

impl EditorconfigWatcher {
    pub fn refresh(&self, changes: BTreeMap<Arc<RelPath>, bool>) {
        if !changes.is_empty() {
            self.requests.unbounded_send(changes).log_err();
        }
    }

    pub fn reload_parent(&self) {
        self.refresh(BTreeMap::from([(RelPath::empty_arc(), true)]));
    }

    pub fn new(
        fs: Arc<dyn Fs>,
        executor: BackgroundExecutor,
        root: Arc<Path>,
        external: bool,
    ) -> (Self, mpsc::UnboundedReceiver<Vec<Update>>) {
        let (requests, mut receiver) = mpsc::unbounded::<BTreeMap<Arc<RelPath>, bool>>();
        let (sender, updates) = mpsc::unbounded();
        let task = executor.clone().spawn(async move {
            let mut timer = future::Fuse::terminated();
            let mut files = BTreeMap::<Arc<RelPath>, FileState>::new();
            loop {
                // A scan and a poll each produce a single batch of settings notifications.
                let changes = futures::select_biased! {
                    () = timer => None,
                    changes = receiver.next() => {
                        let Some(changes) = changes else { break };
                        Some(changes)
                    },
                };
                if let Some(changes) = &changes {
                    for (directory, enabled) in changes {
                        if *enabled {
                            let state = files.entry(directory.clone()).or_default();
                            // A new worktree needs the next successful read, even after an error.
                            if external {
                                state.delivered = None;
                            }
                        } else {
                            files.remove(directory);
                        }
                    }
                }
                let reads = files
                    .iter_mut()
                    .filter(|(directory, _)| {
                        changes
                            .as_ref()
                            .is_none_or(|paths| paths.contains_key(*directory))
                    })
                    .map(|(directory, state)| state.read(fs.as_ref(), &root, directory, external));
                let batch: Vec<_> = future::join_all(reads)
                    .await
                    .into_iter()
                    .flatten()
                    .collect();
                if !batch.is_empty() && sender.unbounded_send(batch).is_err() {
                    break;
                }
                if timer.is_terminated() && !files.is_empty() {
                    timer = executor.timer(poll_interval()).fuse();
                }
            }
        });
        (
            Self {
                requests,
                _task: task,
            },
            updates,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::{FakeFs, RemoveOptions};
    use gpui::TestAppContext;
    use serde_json::json;
    use std::{path::Path, pin::pin, task::Poll};
    use util::path;

    const INITIAL_CONTENT: &str = "[*]\nindent_size = 2\n";
    const UPDATED_CONTENT: &str = "[*]\nindent_size = 4\n";

    fn delivers(content: &str) -> Option<Option<String>> {
        Some(Some(content.to_owned()))
    }

    struct TestWatcher {
        watcher: EditorconfigWatcher,
        updates: mpsc::UnboundedReceiver<Vec<Update>>,
    }

    impl TestWatcher {
        fn new(fs: Arc<dyn Fs>, executor: BackgroundExecutor, root: Arc<Path>) -> Self {
            let (watcher, updates) = EditorconfigWatcher::new(fs, executor, root, true);
            watcher.reload_parent();
            Self { watcher, updates }
        }

        async fn next(&mut self) -> Option<Option<String>> {
            let mut updates = self.updates.next().await.expect("watcher is running");
            assert_eq!(updates.len(), 1);
            updates.pop().expect("one update").content
        }
    }

    fn watch_config(fs: &Arc<FakeFs>, cx: &TestAppContext) -> TestWatcher {
        TestWatcher::new(
            fs.clone(),
            cx.executor(),
            Path::new(path!("/worktree")).into(),
        )
    }

    async fn poll_once(
        watcher: &mut TestWatcher,
        cx: &mut TestAppContext,
    ) -> Poll<Option<Option<String>>> {
        let mut changed = pin!(watcher.next());
        assert!(futures::poll!(changed.as_mut()).is_pending());
        cx.run_until_parked();
        assert!(
            futures::poll!(changed.as_mut()).is_pending(),
            "changes are only found by the next check",
        );
        cx.executor().advance_clock(poll_interval());
        cx.run_until_parked();
        futures::poll!(changed.as_mut())
    }

    #[gpui::test]
    async fn polls_link_chains_without_watching_or_listing_directories(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/"),
            json!({
                "links": {},
                "store": {
                    "release": {},
                    "shared": {
                        "editorconfig": INITIAL_CONTENT,
                        "unrelated": {},
                    },
                },
                "worktree": {},
            }),
        )
        .await;
        for (link, target) in [
            (path!("/links/package"), path!("../store/release")),
            (
                path!("/store/release/editorconfig"),
                path!("../shared/editorconfig"),
            ),
            (
                path!("/worktree/.editorconfig"),
                path!("../links/package/editorconfig"),
            ),
        ] {
            fs.insert_symlink(link, target.into()).await;
        }
        let mut watcher = watch_config(&fs, cx);
        let read_dir_calls = fs.read_dir_call_count();

        assert_eq!(watcher.next().await, delivers(INITIAL_CONTENT));
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Pending);
        let unrelated = Path::new(path!("/store/shared/unrelated"));
        for index in 0..32 {
            fs.write(&unrelated.join(format!("{index}.txt")), b"unrelated")
                .await
                .expect("unrelated file is written");
        }
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Pending);

        fs.write(
            Path::new(path!("/store/shared/editorconfig")),
            UPDATED_CONTENT.as_bytes(),
        )
        .await
        .expect("target updates");
        assert_eq!(
            poll_once(&mut watcher, cx).await,
            Poll::Ready(delivers(UPDATED_CONTENT))
        );
        assert!(fs.watch_calls().is_empty());
        assert_eq!(fs.read_dir_call_count(), read_dir_calls);
    }

    #[gpui::test]
    async fn reload_requests_deliver_unchanged_content_immediately(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/worktree"),
            json!({ ".editorconfig": INITIAL_CONTENT }),
        )
        .await;
        let mut watcher = watch_config(&fs, cx);

        assert_eq!(watcher.next().await, delivers(INITIAL_CONTENT));
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Pending);

        watcher.watcher.reload_parent();
        let mut changed = pin!(watcher.next());
        assert!(futures::poll!(changed.as_mut()).is_pending());
        cx.run_until_parked();
        assert_eq!(
            futures::poll!(changed.as_mut()),
            Poll::Ready(delivers(INITIAL_CONTENT)),
        );
    }

    #[gpui::test]
    async fn keeps_accepted_content_through_persistent_read_failures(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/"),
            json!({
                "target": { "editorconfig": INITIAL_CONTENT },
                "worktree": {},
            }),
        )
        .await;
        fs.insert_symlink(
            path!("/worktree/.editorconfig"),
            path!("../target/editorconfig").into(),
        )
        .await;
        let mut watcher = watch_config(&fs, cx);
        let target = Path::new(path!("/target/editorconfig"));

        assert_eq!(watcher.next().await, delivers(INITIAL_CONTENT));
        fs.write(target, &[0xff])
            .await
            .expect("invalid UTF-8 is written");
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Ready(None));
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Pending);

        fs.write(target, INITIAL_CONTENT.as_bytes())
            .await
            .expect("previous content is restored");
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Ready(None));
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Pending);

        fs.write(target, UPDATED_CONTENT.as_bytes())
            .await
            .expect("updated content is written");
        assert_eq!(
            poll_once(&mut watcher, cx).await,
            Poll::Ready(delivers(UPDATED_CONTENT))
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn recovers_from_a_symlink_loop(cx: &mut TestAppContext) {
        use std::os::unix::fs::symlink;

        let directory = util::test::TempTree::new(json!({}));
        let config = directory.path().join(".editorconfig");
        let target = directory.path().join("target");
        symlink("target", &config).expect("dangling link is created");
        let mut watcher = TestWatcher::new(
            fs::RealFs::new(None, cx.executor()),
            cx.executor(),
            directory.path().into(),
        );
        assert_eq!(watcher.next().await, Some(None));

        symlink(".editorconfig", &target).expect("target links back to the config");
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Ready(None));
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Pending);

        std::fs::remove_file(&target).expect("loop is removed");
        std::fs::write(&target, INITIAL_CONTENT).expect("target is restored");
        assert_eq!(
            poll_once(&mut watcher, cx).await,
            Poll::Ready(delivers(INITIAL_CONTENT))
        );
    }

    #[gpui::test]
    async fn clears_settings_for_non_file_targets_and_deleted_links(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/"), json!({ "target": {}, "worktree": {} }))
            .await;
        let config = Path::new(path!("/worktree/.editorconfig"));
        let target = Path::new(path!("/target/editorconfig"));
        fs.insert_symlink(config, path!("../target/editorconfig").into())
            .await;
        let mut watcher = watch_config(&fs, cx);

        let metadata_calls = fs.metadata_call_count();
        assert_eq!(watcher.next().await, Some(None));
        assert_eq!(fs.metadata_call_count(), metadata_calls);
        fs.write(target, INITIAL_CONTENT.as_bytes())
            .await
            .expect("target is created");
        assert_eq!(
            poll_once(&mut watcher, cx).await,
            Poll::Ready(delivers(INITIAL_CONTENT))
        );

        fs.remove_file(target, Default::default())
            .await
            .expect("target is removed");
        fs.create_dir(target)
            .await
            .expect("target becomes a directory");
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Ready(Some(None)));
        fs.remove_dir(target, Default::default())
            .await
            .expect("directory is removed");
        fs.write(target, INITIAL_CONTENT.as_bytes())
            .await
            .expect("target is restored");
        assert_eq!(
            poll_once(&mut watcher, cx).await,
            Poll::Ready(delivers(INITIAL_CONTENT))
        );

        fs.remove_file(config, Default::default())
            .await
            .expect("physical link is deleted");
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Ready(Some(None)));
        assert_eq!(
            fs.load(target).await.expect("target remains"),
            INITIAL_CONTENT
        );
    }

    #[gpui::test]
    async fn recovers_replaced_target_directories_and_missing_parents(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/"),
            json!({
                "target": { "package": { "config": { "editorconfig": INITIAL_CONTENT } } },
                "worktree": {},
            }),
        )
        .await;
        fs.insert_symlink(
            path!("/worktree/.editorconfig"),
            path!("../target/package/config/editorconfig").into(),
        )
        .await;
        let mut watcher = watch_config(&fs, cx);
        let target_root = Path::new(path!("/target"));
        let package = Path::new(path!("/target/package"));
        let parent = Path::new(path!("/target/package/config"));
        let target = Path::new(path!("/target/package/config/editorconfig"));
        let remove_options = RemoveOptions {
            recursive: true,
            ..Default::default()
        };

        assert_eq!(watcher.next().await, delivers(INITIAL_CONTENT));
        fs.remove_dir(package, remove_options)
            .await
            .expect("target parents are removed");
        fs.write(target, UPDATED_CONTENT.as_bytes())
            .await
            .expect("target parents are replaced before the next check");
        assert_eq!(
            poll_once(&mut watcher, cx).await,
            Poll::Ready(delivers(UPDATED_CONTENT))
        );

        fs.remove_dir(target_root, remove_options)
            .await
            .expect("entire target subtree is removed");
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Ready(Some(None)));
        for directory in [target_root, package, parent] {
            fs.create_dir(directory).await.expect("parent is recreated");
            assert_eq!(poll_once(&mut watcher, cx).await, Poll::Pending);
        }
        fs.write(target, INITIAL_CONTENT.as_bytes())
            .await
            .expect("target is restored");
        assert_eq!(
            poll_once(&mut watcher, cx).await,
            Poll::Ready(delivers(INITIAL_CONTENT))
        );
    }

    #[gpui::test]
    async fn follows_retargeted_links_and_ignores_old_targets(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/"),
            json!({
                "target": {
                    "first": INITIAL_CONTENT,
                    "second": UPDATED_CONTENT,
                },
                "worktree": {},
            }),
        )
        .await;
        let config = Path::new(path!("/worktree/.editorconfig"));
        fs.insert_symlink(config, path!("../target/first").into())
            .await;
        let mut watcher = watch_config(&fs, cx);

        assert_eq!(watcher.next().await, delivers(INITIAL_CONTENT));
        fs.insert_symlink(config, path!("../target/second").into())
            .await;
        assert_eq!(
            poll_once(&mut watcher, cx).await,
            Poll::Ready(delivers(UPDATED_CONTENT))
        );

        fs.write(Path::new(path!("/target/first")), b"obsolete")
            .await
            .expect("old target updates");
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Pending);

        fs.write(
            Path::new(path!("/target/second")),
            INITIAL_CONTENT.as_bytes(),
        )
        .await
        .expect("current target updates");
        assert_eq!(
            poll_once(&mut watcher, cx).await,
            Poll::Ready(delivers(INITIAL_CONTENT))
        );
    }

    #[gpui::test]
    async fn skips_empty_and_dangling_configs_until_they_yield_content(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/"), json!({ "shared": {}, "worktree": {} }))
            .await;
        let config = Path::new(path!("/worktree/.editorconfig"));
        let mut watcher = watch_config(&fs, cx);

        assert_eq!(watcher.next().await, Some(None));
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Pending);

        fs.write(config, b"")
            .await
            .expect("empty config is created");
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Pending);
        fs.remove_file(config, Default::default())
            .await
            .expect("empty config is deleted");
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Pending);

        fs.insert_symlink(config, path!("../shared/editorconfig").into())
            .await;
        assert_eq!(poll_once(&mut watcher, cx).await, Poll::Pending);
        fs.write(
            Path::new(path!("/shared/editorconfig")),
            INITIAL_CONTENT.as_bytes(),
        )
        .await
        .expect("link target is created");
        assert_eq!(
            poll_once(&mut watcher, cx).await,
            Poll::Ready(delivers(INITIAL_CONTENT))
        );
    }
}
