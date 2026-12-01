use crate::{settings_content::SettingsContent, settings_store::SettingsStore};
use collections::HashSet;
use fs::{Fs, PathEventKind};
use futures::{StreamExt, channel::mpsc};
use gpui::{App, BackgroundExecutor, ReadGlobal};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;

    use gpui::TestAppContext;
    use serde_json::json;
    use std::path::Path;

    fn assert_contents(received: Option<Option<String>>, expected: Option<Option<&str>>) {
        assert_eq!(received.as_ref().map(|value| value.as_deref()), expected);
    }

    #[gpui::test]
    async fn test_watch_config_dir_reloads_tracked_file_on_rescan(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let fs = FakeFs::new(cx.background_executor.clone());
        let config_dir = PathBuf::from("/root/config");
        let settings_path = PathBuf::from("/root/config/settings.json");

        fs.insert_tree(
            Path::new("/root"),
            json!({
                "config": {
                    "settings.json": "A"
                }
            }),
        )
        .await;

        let mut rx = watch_config_dir(
            &cx.background_executor,
            fs.clone(),
            config_dir.clone(),
            HashSet::from_iter([settings_path.clone()]),
        );

        assert_eq!(rx.next().await.as_deref(), Some("A"));
        cx.run_until_parked();

        fs.pause_events();
        fs.insert_file(&settings_path, b"B".to_vec()).await;
        fs.clear_buffered_events();

        fs.emit_fs_event(&settings_path, Some(PathEventKind::Rescan));
        fs.unpause_events_and_flush();
        assert_eq!(rx.next().await.as_deref(), Some("B"));

        fs.pause_events();
        fs.insert_file(&settings_path, b"A".to_vec()).await;
        fs.clear_buffered_events();

        fs.emit_fs_event(&config_dir, Some(PathEventKind::Rescan));
        fs.unpause_events_and_flush();
        assert_eq!(rx.next().await.as_deref(), Some("A"));
    }

    #[gpui::test]
    async fn test_watch_config_file_reloads_when_parent_dir_is_symlink(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let fs = FakeFs::new(cx.background_executor.clone());
        let config_settings_path = PathBuf::from("/root/.config/zed/settings.json");
        let target_settings_path = PathBuf::from("/root/dotfiles/zed/settings.json");

        fs.insert_tree(
            Path::new("/root"),
            json!({
                ".config": {},
                "dotfiles": {
                    "zed": {
                        "settings.json": "A"
                    }
                }
            }),
        )
        .await;

        fs.create_symlink(
            Path::new("/root/.config/zed"),
            PathBuf::from("/root/dotfiles/zed"),
        )
        .await
        .unwrap();

        let (mut rx, _task) =
            watch_config_file(&cx.background_executor, fs.clone(), config_settings_path);
        assert_eq!(rx.next().await.as_deref(), Some("A"));

        fs.insert_file(&target_settings_path, b"B".to_vec()).await;
        assert_eq!(rx.next().await.as_deref(), Some("B"));
    }

    #[gpui::test]
    async fn test_watch_config_file_with_replacements_watches_before_reading(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let fs = FakeFs::new(cx.background_executor.clone());
        let settings_path = PathBuf::from("/root/config/settings.json");

        fs.insert_tree(Path::new("/root"), json!({ "config": {} }))
            .await;
        fs.create_file_with_content_before_next_watch_add(
            "/root/config",
            &settings_path,
            r#"{"tab_size": 8}"#.as_bytes().to_vec(),
        );

        let (mut rx, _task) = watch_config_file_with_replacements(
            &cx.background_executor,
            fs.clone(),
            settings_path,
            PathBuf::from("/root"),
        );
        assert_contents(rx.next().await, Some(Some(r#"{"tab_size": 8}"#)));
    }

    #[gpui::test]
    async fn test_watch_config_file_with_replacements_skips_poll_target_parent(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let fs = FakeFs::new(cx.background_executor.clone());
        let settings_path = PathBuf::from("/repo/.zed/settings.json");

        fs.insert_tree(
            Path::new("/"),
            json!({
                "repo": {},
                "mnt": {
                    "team": {
                        "config": {
                            "settings.json": "A"
                        }
                    }
                }
            }),
        )
        .await;
        fs.create_symlink(Path::new("/repo/.zed"), PathBuf::from("/mnt/team/config"))
            .await
            .unwrap();
        fs.set_requires_poll_watcher("/mnt/team", true);

        let (mut rx, _task) = watch_config_file_with_replacements(
            &cx.background_executor,
            fs.clone(),
            settings_path,
            PathBuf::from("/repo"),
        );
        assert_contents(rx.next().await, Some(Some("A")));

        let watch_calls = fs.watch_calls();
        assert!(watch_calls.contains(&PathBuf::from("/mnt/team/config")));
        assert!(!watch_calls.contains(&PathBuf::from("/mnt/team")));
    }

    #[gpui::test]
    async fn test_watch_config_file_with_replacements_reports_presence_and_absence(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let fs = FakeFs::new(cx.background_executor.clone());
        let settings_path = PathBuf::from("/root/config/settings.json");

        fs.insert_tree(Path::new("/root"), json!({ "config": {} }))
            .await;

        let (mut rx, _task) = watch_config_file_with_replacements(
            &cx.background_executor,
            fs.clone(),
            settings_path.clone(),
            PathBuf::from("/root"),
        );
        assert_contents(rx.next().await, Some(None));

        fs.insert_file(&settings_path, b"{\"tab_size\": 8}".to_vec())
            .await;
        assert_contents(rx.next().await, Some(Some("{\"tab_size\": 8}")));

        fs.remove_file(&settings_path, Default::default())
            .await
            .unwrap();
        assert_contents(rx.next().await, Some(None));
    }

    #[gpui::test]
    async fn test_watch_config_file_with_replacements_follows_symlink_retarget(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let fs = FakeFs::new(cx.background_executor.clone());
        let settings_path = PathBuf::from("/root/.zed/settings.json");
        let symlink_path = PathBuf::from("/root/.zed");

        fs.insert_tree(
            Path::new("/"),
            json!({
                "root": {},
                "config-a": {
                    "settings.json": "A"
                },
                "config-b": {
                    "settings.json": "B"
                },
            }),
        )
        .await;
        fs.create_symlink(&symlink_path, PathBuf::from("/config-a"))
            .await
            .unwrap();

        let (mut rx, _task) = watch_config_file_with_replacements(
            &cx.background_executor,
            fs.clone(),
            settings_path,
            PathBuf::from("/root"),
        );
        assert_contents(rx.next().await, Some(Some("A")));

        fs.pause_events();
        fs.remove_file(&symlink_path, Default::default())
            .await
            .unwrap();
        fs.create_symlink(&symlink_path, PathBuf::from("/config-b"))
            .await
            .unwrap();
        fs.unpause_events_and_flush();
        assert_contents(rx.next().await, Some(Some("B")));

        fs.remove_file(Path::new("/config-b/settings.json"), Default::default())
            .await
            .unwrap();
        assert_contents(rx.next().await, Some(None));
    }

    #[gpui::test]
    async fn test_watch_config_file_with_replacements_rebuilds_replaced_dir(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let fs = FakeFs::new(cx.background_executor.clone());
        let config_dir = PathBuf::from("/root/config");
        let settings_path = PathBuf::from("/root/config/settings.json");

        fs.insert_tree(
            Path::new("/root"),
            json!({ "config": { "settings.json": "A" } }),
        )
        .await;

        let (mut rx, _task) = watch_config_file_with_replacements(
            &cx.background_executor,
            fs.clone(),
            settings_path.clone(),
            PathBuf::from("/root"),
        );
        assert_contents(rx.next().await, Some(Some("A")));

        fs.pause_events();
        fs.remove_dir(
            &config_dir,
            fs::RemoveOptions {
                recursive: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        fs.create_dir(&config_dir).await.unwrap();
        fs.insert_file(&settings_path, b"B".to_vec()).await;
        fs.unpause_events_and_flush();
        assert_contents(rx.next().await, Some(Some("B")));
    }

    #[gpui::test]
    async fn test_watch_config_file_with_replacements_recovers_from_overflow(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let fs = FakeFs::new(cx.background_executor.clone());
        let settings_path = PathBuf::from("/root/config/settings.json");

        fs.insert_tree(
            Path::new("/root"),
            json!({ "config": { "settings.json": "A" } }),
        )
        .await;

        let (mut rx, _task) = watch_config_file_with_replacements(
            &cx.background_executor,
            fs.clone(),
            settings_path.clone(),
            PathBuf::from("/root"),
        );
        assert_contents(rx.next().await, Some(Some("A")));

        fs.pause_events();
        fs.insert_file(&settings_path, b"B".to_vec()).await;
        fs.clear_buffered_events();
        fs.simulate_watcher_overflow("/root");
        fs.unpause_events_and_flush();
        assert_contents(rx.next().await, Some(Some("B")));
    }
}

pub const EMPTY_THEME_NAME: &str = "empty-theme";

/// Settings for visual tests that use proper fonts instead of Courier.
/// Uses Helvetica Neue for UI (sans-serif) and Menlo for code (monospace),
/// which are available on all macOS systems.
#[cfg(any(test, feature = "test-support"))]
pub fn visual_test_settings() -> String {
    let mut value =
        crate::parse_json_with_comments::<serde_json::Value>(crate::default_settings().as_ref())
            .unwrap();
    util::merge_non_null_json_value_into(
        serde_json::json!({
            "ui_font_family": ".SystemUIFont",
            "ui_font_features": {},
            "ui_font_size": 14,
            "ui_font_fallback": [],
            "buffer_font_family": "Menlo",
            "buffer_font_features": {},
            "buffer_font_size": 14,
            "buffer_font_fallbacks": [],
            "theme": EMPTY_THEME_NAME,
        }),
        &mut value,
    );
    value.as_object_mut().unwrap().remove("languages");
    serde_json::to_string(&value).unwrap()
}

#[cfg(any(test, feature = "test-support"))]
pub fn test_settings() -> &'static str {
    static CACHED: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let mut value = crate::parse_json_with_comments::<serde_json::Value>(
            crate::default_settings().as_ref(),
        )
        .unwrap();
        #[cfg(not(target_os = "windows"))]
        util::merge_non_null_json_value_into(
            serde_json::json!({
                "format_on_save": "on",
                "ui_font_family": "Courier",
                "ui_font_features": {},
                "ui_font_size": 14,
                "ui_font_fallback": [],
                "buffer_font_family": "Courier",
                "buffer_font_features": {},
                "buffer_font_size": 14,
                "buffer_font_fallbacks": [],
                "theme": EMPTY_THEME_NAME,
            }),
            &mut value,
        );
        #[cfg(target_os = "windows")]
        util::merge_non_null_json_value_into(
            serde_json::json!({
                "format_on_save": "on",
                "ui_font_family": "Courier New",
                "ui_font_features": {},
                "ui_font_size": 14,
                "ui_font_fallback": [],
                "buffer_font_family": "Courier New",
                "buffer_font_features": {},
                "buffer_font_size": 14,
                "buffer_font_fallbacks": [],
                "theme": EMPTY_THEME_NAME,
            }),
            &mut value,
        );
        value.as_object_mut().unwrap().remove("languages");
        serde_json::to_string(&value).unwrap()
    });
    &CACHED
}

pub fn watch_config_file(
    executor: &BackgroundExecutor,
    fs: Arc<dyn Fs>,
    path: PathBuf,
) -> (mpsc::UnboundedReceiver<String>, gpui::Task<()>) {
    let (tx, rx) = mpsc::unbounded();
    let task = executor.spawn(async move {
        let path = fs.canonicalize(&path).await.unwrap_or_else(|_| path);
        let (events, _) = fs.watch(&path, Duration::from_millis(100)).await;
        futures::pin_mut!(events);

        let contents = fs.load(&path).await.unwrap_or_default();
        if tx.unbounded_send(contents).is_err() {
            return;
        }

        loop {
            if events.next().await.is_none() {
                break;
            }

            if let Ok(contents) = fs.load(&path).await
                && tx.unbounded_send(contents).is_err()
            {
                break;
            }
        }
    });
    (rx, task)
}

pub fn watch_config_file_with_replacements(
    executor: &BackgroundExecutor,
    fs: Arc<dyn Fs>,
    settings_path: PathBuf,
    watch_root: PathBuf,
) -> (mpsc::UnboundedReceiver<Option<String>>, gpui::Task<()>) {
    let (tx, rx) = mpsc::unbounded();
    let task = executor.spawn({
        let executor = executor.clone();
        async move {
            let case_sensitive = fs.is_path_case_sensitive(&settings_path);
            let mut previous_watches: Vec<Arc<dyn fs::Watcher>> = Vec::new();
            let mut backoff = Duration::from_millis(100);
            loop {
                let literal_parent = settings_path
                    .parent()
                    .unwrap_or(settings_path.as_path())
                    .to_path_buf();
                let mut lifecycle_paths = vec![literal_parent.clone()];
                let mut current = literal_parent.as_path();
                while current != watch_root.as_path() {
                    let Some(parent) = current.parent() else {
                        break;
                    };
                    lifecycle_paths.push(parent.to_path_buf());
                    current = parent;
                }
                lifecycle_paths.push(watch_root.clone());

                let mut registered = HashSet::default();
                let mut streams = Vec::new();
                let mut watches = Vec::new();
                for path in &lifecycle_paths {
                    if registered.insert(watch_key(path, case_sensitive)) {
                        let (stream, watcher) = fs.watch(path, Duration::from_millis(100)).await;
                        streams.push(stream);
                        watches.push(watcher);
                    }
                }

                let canonical_parent = fs.canonicalize(&literal_parent).await.ok();
                let canonical_settings = fs.canonicalize(&settings_path).await.ok();
                if let Some(parent) = canonical_parent.as_ref() {
                    if parent.as_path() != literal_parent.as_path() {
                        lifecycle_paths.push(parent.clone());
                    }
                    if let Some(grandparent) = parent.parent()
                        && !watch_root.starts_with(grandparent)
                        && !fs.requires_poll_watcher(grandparent)
                    {
                        lifecycle_paths.push(grandparent.to_path_buf());
                    }
                }
                let mut content_paths = vec![settings_path.clone()];
                if let Some(path) = canonical_settings
                    && path != settings_path
                {
                    content_paths.push(path);
                }

                for path in lifecycle_paths.iter().chain(content_paths.iter()) {
                    if registered.insert(watch_key(path, case_sensitive)) {
                        let (stream, watcher) = fs.watch(path, Duration::from_millis(100)).await;
                        streams.push(stream);
                        watches.push(watcher);
                    }
                }

                let lifecycle_keys: HashSet<PathBuf> = lifecycle_paths
                    .iter()
                    .map(|path| watch_key(path, case_sensitive))
                    .collect();
                let content_keys: HashSet<PathBuf> = content_paths
                    .iter()
                    .map(|path| watch_key(path, case_sensitive))
                    .collect();

                let initial = read_config_contents(fs.as_ref(), &settings_path).await;
                if let Some(contents) = initial
                    && tx.unbounded_send(contents).is_err()
                {
                    return;
                }

                drop(previous_watches);
                previous_watches = watches;

                let mut events = futures::stream::select_all(streams);
                let mut invalidated = false;
                while let Some(batch) = events.next().await {
                    backoff = Duration::from_millis(100);
                    let mut reload = false;
                    for event in batch {
                        let key = watch_key(&event.path, case_sensitive);
                        let parent_key = event
                            .path
                            .parent()
                            .map(|parent| watch_key(parent, case_sensitive));
                        if content_keys.contains(&key) {
                            reload = true;
                        } else if lifecycle_keys.contains(&key)
                            || parent_key.is_some_and(|key| lifecycle_keys.contains(&key))
                        {
                            invalidated = true;
                            break;
                        }
                    }
                    if invalidated {
                        break;
                    }
                    if reload
                        && let Some(contents) =
                            read_config_contents(fs.as_ref(), &settings_path).await
                        && tx.unbounded_send(contents).is_err()
                    {
                        return;
                    }
                }
                drop(events);
                if !invalidated {
                    executor.timer(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                }
            }
        }
    });
    (rx, task)
}

fn watch_key(path: &Path, case_sensitive: bool) -> PathBuf {
    let path = util::paths::SanitizedPath::new(path)
        .as_path()
        .to_path_buf();
    if case_sensitive {
        path
    } else {
        path.to_string_lossy().to_lowercase().into()
    }
}

async fn read_config_contents(fs: &dyn Fs, path: &Path) -> Option<Option<String>> {
    let metadata = match fs.metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) => {
            log::error!("failed to inspect {path:?}: {error:#}");
            return None;
        }
    };
    if metadata.is_none() || !fs.is_file(path).await {
        return Some(None);
    }
    match fs.load(path).await {
        Ok(contents) => Some(Some(contents)),
        Err(error) => {
            log::error!("failed to load {path:?}: {error:#}");
            None
        }
    }
}

pub fn watch_config_dir(
    executor: &BackgroundExecutor,
    fs: Arc<dyn Fs>,
    dir_path: PathBuf,
    config_paths: HashSet<PathBuf>,
) -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded();
    executor
        .spawn(async move {
            for file_path in &config_paths {
                if fs.metadata(file_path).await.is_ok_and(|v| v.is_some())
                    && let Ok(contents) = fs.load(file_path).await
                    && tx.unbounded_send(contents).is_err()
                {
                    return;
                }
            }

            let (events, _) = fs.watch(&dir_path, Duration::from_millis(100)).await;
            futures::pin_mut!(events);

            while let Some(event_batch) = events.next().await {
                for event in event_batch {
                    if config_paths.contains(&event.path) {
                        match event.kind {
                            Some(PathEventKind::Removed) => {
                                if tx.unbounded_send(String::new()).is_err() {
                                    return;
                                }
                            }
                            Some(PathEventKind::Created) | Some(PathEventKind::Changed) => {
                                if let Ok(contents) = fs.load(&event.path).await
                                    && tx.unbounded_send(contents).is_err()
                                {
                                    return;
                                }
                            }
                            Some(PathEventKind::Rescan) => {
                                for file_path in &config_paths {
                                    if let Ok(contents) = fs.load(file_path).await
                                        && tx.unbounded_send(contents).is_err()
                                    {
                                        return;
                                    }
                                }
                            }
                            _ => {}
                        }
                    } else if matches!(event.kind, Some(PathEventKind::Rescan))
                        && event.path == dir_path
                    {
                        for file_path in &config_paths {
                            if let Ok(contents) = fs.load(file_path).await
                                && tx.unbounded_send(contents).is_err()
                            {
                                return;
                            }
                        }
                    }
                }
            }
        })
        .detach();

    rx
}

pub fn update_settings_file(
    fs: Arc<dyn Fs>,
    cx: &App,
    update: impl 'static + Send + FnOnce(&mut SettingsContent, &App),
) {
    SettingsStore::global(cx).update_settings_file(fs, update)
}

pub fn update_settings_file_with_completion(
    fs: Arc<dyn Fs>,
    cx: &App,
    update: impl 'static + Send + FnOnce(&mut SettingsContent, &App),
) -> futures::channel::oneshot::Receiver<anyhow::Result<()>> {
    SettingsStore::global(cx).update_settings_file_with_completion(fs, update)
}
