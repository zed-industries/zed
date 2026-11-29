mod classifier;
mod document;
mod engine;
mod merge;
mod server;
mod sync_path;

#[cfg(test)]
mod settings_sync_tests;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use client::Client;
use cloud_api_client::websocket_protocol::MessageToClient;
use fs::Fs;
use futures::StreamExt as _;
use gpui::{App, AppContext as _, Entity, Global, Task};
use settings::SettingsStore;
use sha2::{Digest as _, Sha256};

pub use cloud_api_client::{
    ListSyncedSettingsHistoryResponse, SyncedSettingsGroupTarget, SyncedSettingsHost,
};
pub use document::{FirstSyncChoice, FirstSyncPreview, keep_exclusions_through_migration};
#[cfg(any(test, feature = "test-support"))]
pub use engine::lock_as_another_zed;
pub use engine::{
    EraseScope, LastSync, PendingDecision, SettingsSyncEngine, SettingsSyncEvent, StopReason,
    SyncConflict, SyncStatus,
};
pub use merge::{Change, Conflict};
#[cfg(any(test, feature = "test-support"))]
pub use server::{FakeSettingsSyncBackend, FakeSettingsSyncServer};
pub use sync_path::SyncPath;

const MAX_HOST_LABEL_CHARS: usize = 128;

pub fn init(client: &Arc<Client>, fs: Arc<dyn Fs>, cx: &mut App) {
    let server = Arc::new(server::CloudSettingsSyncServer::new(client.clone()));
    let engine = cx.new(|cx| SettingsSyncEngine::new(server, fs, state_dir(), cx));

    client.add_message_to_client_handler({
        let engine = engine.downgrade();
        move |message, cx| match message {
            MessageToClient::SyncedSettingsChanged {
                group_id,
                kind,
                version,
            } => {
                engine
                    .update(cx, |engine, _| {
                        engine.handle_remote_changed(group_id, kind, *version)
                    })
                    .ok();
            }
            MessageToClient::UserUpdated
            | MessageToClient::NotificationsUpdated
            | MessageToClient::SettingsUpdated => {}
        }
    });

    let mut changes = futures::stream::select(
        client.cloud_connection_id().map(|_| None),
        client.status().map({
            let client = client.clone();
            // With the account: it is known only at the end of a sign-in, in a step that
            // the two flags do not tell from the ones before.
            move |status| {
                let account_id = client.cloud_client().user_id();
                Some((status.is_connected(), status.is_signed_out(), account_id))
            }
        }),
    );
    let refresh_on_reconnect = cx.spawn({
        let engine = engine.downgrade();
        async move |cx| {
            let mut last_status = None;
            while let Some(change) = changes.next().await {
                // The steps of a reconnect, which can repeat for hours, are no reason to sync:
                // only a new connection, a sign-in and a sign-out are.
                if change.is_some() && change == last_status {
                    continue;
                }
                last_status = change.or(last_status);
                // Whoever shows what the engine holds follows the account at once, not
                // only when the cycle that this starts has its turn.
                let refreshed = engine.update(cx, |engine, cx| {
                    engine.refresh();
                    cx.notify();
                });
                if refreshed.is_err() {
                    break;
                }
            }
        }
    });

    cx.set_global(GlobalSettingsSyncEngine {
        engine,
        _refresh_on_reconnect: refresh_on_reconnect,
    });
}

#[cfg(any(test, feature = "test-support"))]
pub fn init_test(
    server: Arc<FakeSettingsSyncServer>,
    fs: Arc<dyn Fs>,
    state_dir: PathBuf,
    cx: &mut App,
) -> Entity<SettingsSyncEngine> {
    let engine = cx.new(|cx| SettingsSyncEngine::new(server, fs, state_dir, cx));
    cx.set_global(GlobalSettingsSyncEngine {
        engine: engine.clone(),
        _refresh_on_reconnect: Task::ready(()),
    });
    engine
}

pub fn engine(cx: &App) -> Option<Entity<SettingsSyncEngine>> {
    cx.try_global::<GlobalSettingsSyncEngine>()
        .map(|global| global.engine.clone())
}

pub(crate) fn set_sync_enabled(enabled: bool, fs: Arc<dyn Fs>, cx: &App) -> Task<Result<()>> {
    cx.spawn(async move |cx| {
        let switch = [merge::SETTINGS_SYNC_KEY, merge::ENABLED_KEY];
        let edit = move |text: &str| {
            let new_text = merge::with_value_at(text, &switch, serde_json::Value::Bool(enabled))?;
            Ok(Some(new_text))
        };
        engine::edit_settings_file(&fs, edit, cx).await?;
        Ok(())
    })
}

/// The JSON pointers, `*` standing for any one key, of the settings that never sync.
/// They apply at the root of the settings and inside every platform, release channel and
/// profile block.
pub fn built_in_exclusions() -> Vec<String> {
    document::BUILT_IN_SETTINGS_EXCLUSIONS
        .iter()
        .map(|pattern| sync_path::SyncPath::from_segments(pattern.iter().copied()).to_string())
        .collect()
}

pub fn device_bound_settings() -> Vec<(String, &'static [&'static str])> {
    document::DEVICE_BOUND_SETTINGS
        .iter()
        .map(|(pattern, settings)| {
            let pointer = sync_path::SyncPath::from_segments(pattern.iter().copied());
            (pointer.to_string(), *settings)
        })
        .collect()
}

pub fn exclude_list(cx: &App) -> Vec<String> {
    cx.try_global::<SettingsStore>()
        .and_then(|store| store.raw_user_settings())
        .and_then(|settings| settings.settings_sync.as_ref()?.exclude.clone())
        .unwrap_or_default()
}

pub fn default_host_label() -> String {
    sysinfo::System::host_name()
        .map(|name| {
            name.trim()
                .chars()
                .take(MAX_HOST_LABEL_CHARS)
                .collect::<String>()
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| String::from("Unnamed device"))
}

struct GlobalSettingsSyncEngine {
    engine: Entity<SettingsSyncEngine>,
    _refresh_on_reconnect: Task<()>,
}

impl Global for GlobalSettingsSyncEngine {}

/// The sync state belongs to one settings file: release channels that share the file share
/// the state, and another config directory gets its own.
fn state_dir() -> PathBuf {
    let settings_path = paths::settings_file().as_os_str().as_encoded_bytes();
    let digest = Sha256::digest(settings_path);
    let name = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    paths::data_dir().join("settings_sync").join(name)
}
