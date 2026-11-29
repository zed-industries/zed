use std::sync::Arc;

use async_trait::async_trait;
use client::Client;
use cloud_api_client::{
    ClientApiError, GetSyncedSettingsResponse, GetSyncedSettingsRevisionResponse,
    JoinSyncedSettingsGroupBody, ListSyncedSettingsHistoryResponse, SYNCED_SETTINGS_KIND_SETTINGS,
    SyncedSettingsGroupTarget, SyncedSettingsHost, UpdateSyncedSettingsBody,
    UpdateSyncedSettingsHostBody,
};
use http_client::StatusCode;
use serde::Deserialize;

#[cfg(any(test, feature = "test-support"))]
pub use fake::{FakeSettingsSyncBackend, FakeSettingsSyncServer};

/// Who a request is made for. A request never goes out for another account than the one
/// its cycle started with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub account_id: u32,
    pub system_id: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("another device changed the synced settings first")]
    Conflict,
    #[error("this device is not in that sync group anymore")]
    GroupChanged,
    #[error("the settings are too large to sync")]
    TooLarge,
    #[error("settings sync is not available for this account")]
    Unavailable,
    /// The cloud refused the request, and will refuse it again.
    #[error("{0}")]
    Rejected(String),
    /// The request may succeed later.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[async_trait]
pub trait SettingsSyncServer: Send + Sync {
    fn identity(&self) -> Option<Identity>;
    async fn fetch(&self, identity: &Identity) -> Result<GetSyncedSettingsResponse, ServerError>;
    async fn push(
        &self,
        identity: &Identity,
        body: UpdateSyncedSettingsBody,
    ) -> Result<u64, ServerError>;
    async fn erase(&self, identity: &Identity, group_id: Option<&str>) -> Result<(), ServerError>;
    async fn list_hosts(&self, identity: &Identity)
    -> Result<Vec<SyncedSettingsHost>, ServerError>;
    async fn join_group(
        &self,
        identity: &Identity,
        label: String,
        group: SyncedSettingsGroupTarget,
    ) -> Result<SyncedSettingsHost, ServerError>;
    /// Renames the host of `identity`.
    async fn rename_host(&self, identity: &Identity, label: String) -> Result<(), ServerError>;
    async fn remove_host(
        &self,
        identity: &Identity,
        host_system_id: &str,
    ) -> Result<(), ServerError>;
    async fn list_history(
        &self,
        identity: &Identity,
    ) -> Result<ListSyncedSettingsHistoryResponse, ServerError>;
    async fn get_revision(
        &self,
        identity: &Identity,
        version: u64,
    ) -> Result<GetSyncedSettingsRevisionResponse, ServerError>;
}

pub struct CloudSettingsSyncServer {
    client: Arc<Client>,
}

impl CloudSettingsSyncServer {
    pub fn new(client: Arc<Client>) -> Self {
        Self { client }
    }
}

#[async_trait]
impl SettingsSyncServer for CloudSettingsSyncServer {
    fn identity(&self) -> Option<Identity> {
        Some(Identity {
            account_id: self.client.cloud_client().user_id()?,
            system_id: self.client.telemetry().system_id()?.to_string(),
        })
    }

    async fn fetch(&self, identity: &Identity) -> Result<GetSyncedSettingsResponse, ServerError> {
        Ok(self
            .client
            .cloud_client()
            .get_synced_settings(
                identity.account_id,
                &identity.system_id,
                SYNCED_SETTINGS_KIND_SETTINGS,
            )
            .await?)
    }

    async fn push(
        &self,
        identity: &Identity,
        body: UpdateSyncedSettingsBody,
    ) -> Result<u64, ServerError> {
        Ok(self
            .client
            .cloud_client()
            .update_synced_settings(identity.account_id, &identity.system_id, body)
            .await?
            .version)
    }

    async fn erase(&self, identity: &Identity, group_id: Option<&str>) -> Result<(), ServerError> {
        Ok(self
            .client
            .cloud_client()
            .erase_synced_settings(identity.account_id, &identity.system_id, group_id)
            .await?)
    }

    async fn list_hosts(
        &self,
        identity: &Identity,
    ) -> Result<Vec<SyncedSettingsHost>, ServerError> {
        Ok(self
            .client
            .cloud_client()
            .list_synced_settings_hosts(identity.account_id, &identity.system_id)
            .await?
            .hosts)
    }

    async fn join_group(
        &self,
        identity: &Identity,
        label: String,
        group: SyncedSettingsGroupTarget,
    ) -> Result<SyncedSettingsHost, ServerError> {
        Ok(self
            .client
            .cloud_client()
            .join_synced_settings_group(
                identity.account_id,
                &identity.system_id,
                JoinSyncedSettingsGroupBody { label, group },
            )
            .await?
            .host)
    }

    async fn rename_host(&self, identity: &Identity, label: String) -> Result<(), ServerError> {
        self.client
            .cloud_client()
            .update_synced_settings_host(
                identity.account_id,
                &identity.system_id,
                &identity.system_id,
                UpdateSyncedSettingsHostBody { label },
            )
            .await?;
        Ok(())
    }

    async fn remove_host(
        &self,
        identity: &Identity,
        host_system_id: &str,
    ) -> Result<(), ServerError> {
        Ok(self
            .client
            .cloud_client()
            .delete_synced_settings_host(identity.account_id, &identity.system_id, host_system_id)
            .await?)
    }

    async fn list_history(
        &self,
        identity: &Identity,
    ) -> Result<ListSyncedSettingsHistoryResponse, ServerError> {
        Ok(self
            .client
            .cloud_client()
            .list_synced_settings_history(
                identity.account_id,
                &identity.system_id,
                SYNCED_SETTINGS_KIND_SETTINGS,
            )
            .await?)
    }

    async fn get_revision(
        &self,
        identity: &Identity,
        version: u64,
    ) -> Result<GetSyncedSettingsRevisionResponse, ServerError> {
        Ok(self
            .client
            .cloud_client()
            .get_synced_settings_revision(
                identity.account_id,
                &identity.system_id,
                SYNCED_SETTINGS_KIND_SETTINGS,
                version,
            )
            .await?)
    }
}

impl From<ClientApiError> for ServerError {
    fn from(error: ClientApiError) -> Self {
        let ClientApiError::ServerError { status, body, .. } = &error else {
            return Self::Other(error.into());
        };
        let response = serde_json::from_str::<ErrorResponse>(body).ok();
        match (*status, response) {
            (StatusCode::PAYLOAD_TOO_LARGE, _) => Self::TooLarge,
            (StatusCode::CONFLICT, Some(response))
                if response.code == "settings_sync_group_changed" =>
            {
                Self::GroupChanged
            }
            (StatusCode::CONFLICT, _) => Self::Conflict,
            // The cloud answers with a bare 404 while the feature is off for the account.
            (StatusCode::NOT_FOUND, None) => Self::Unavailable,
            (status, Some(response))
                if status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS =>
            {
                Self::Rejected(response.message)
            }
            _ => Self::Other(error.into()),
        }
    }
}

#[derive(Deserialize)]
struct ErrorResponse {
    code: String,
    message: String,
}

#[cfg(any(test, feature = "test-support"))]
mod fake {
    use std::collections::{BTreeMap, HashMap};

    use cloud_api_client::{
        SyncedSettings, SyncedSettingsPathProvenance, SyncedSettingsRevision,
        SyncedSettingsRevisionSummary, Timestamp,
    };
    use parking_lot::Mutex;
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use serde_json::Value;

    use super::*;
    use crate::sync_path::SyncPath;

    const FAKE_ACCOUNT_ID: u32 = 1;
    /// As many versions of a document as the cloud keeps.
    const KEPT_REVISIONS: u64 = 20;

    #[derive(Default)]
    pub struct FakeSettingsSyncBackend {
        state: Mutex<BackendState>,
    }

    #[derive(Default)]
    struct BackendState {
        hosts: Vec<SyncedSettingsHost>,
        documents: HashMap<String, FakeDocument>,
        group_count: usize,
        unavailable: bool,
        failures: Vec<&'static str>,
        before_push: Option<Box<dyn FnOnce(&FakeSettingsSyncBackend) + Send>>,
        after_fetch: Option<Box<dyn FnOnce() + Send>>,
        loses_next_push_answer: bool,
        pushes: Vec<UpdateSyncedSettingsBody>,
        fetch_count: usize,
    }

    struct FakeDocument {
        head: SyncedSettings,
        revisions: Vec<SyncedSettingsRevision>,
    }

    impl FakeSettingsSyncBackend {
        pub fn document(&self, group_id: &str) -> Option<SyncedSettings> {
            let state = self.state.lock();
            Some(state.documents.get(group_id)?.head.clone())
        }

        pub fn hosts(&self) -> Vec<SyncedSettingsHost> {
            self.state.lock().hosts.clone()
        }

        pub fn pushes(&self) -> Vec<UpdateSyncedSettingsBody> {
            self.state.lock().pushes.clone()
        }

        pub fn fetch_count(&self) -> usize {
            self.state.lock().fetch_count
        }

        pub fn set_unavailable(&self, unavailable: bool) {
            self.state.lock().unavailable = unavailable;
        }

        pub fn fail_next_requests(&self, messages: impl IntoIterator<Item = &'static str>) {
            self.state.lock().failures.extend(messages);
        }

        /// Takes the next push, and fails to tell its sender.
        pub fn lose_next_push_answer(&self) {
            self.state.lock().loses_next_push_answer = true;
        }

        /// Runs `race` when the next push arrives, before the push is looked at.
        pub fn before_next_push(&self, race: impl FnOnce(&Self) + Send + 'static) {
            self.state.lock().before_push = Some(Box::new(race));
        }

        /// Runs `race` when the next fetch is answered, before its sender has the answer.
        pub fn after_next_fetch(&self, race: impl FnOnce() + Send + 'static) {
            self.state.lock().after_fetch = Some(Box::new(race));
        }

        pub fn write_as_new_host(&self, system_id: &str, doc: Value) -> String {
            let group_id = {
                let mut state = self.state.lock();
                state.group_count += 1;
                let group_id = format!("group-{}", state.group_count);
                state.hosts.push(SyncedSettingsHost {
                    system_id: system_id.to_string(),
                    label: system_id.to_string(),
                    group_id: group_id.clone(),
                    last_synced_at: None,
                });
                group_id
            };
            self.write(&group_id, system_id, doc);
            group_id
        }

        pub fn write(&self, group_id: &str, system_id: &str, doc: Value) -> u64 {
            let mut state = self.state.lock();
            let base_version = state
                .documents
                .get(group_id)
                .map(|document| document.head.version);
            state
                .commit(
                    system_id,
                    UpdateSyncedSettingsBody {
                        kind: cloud_api_client::SYNCED_SETTINGS_KIND_SETTINGS.to_string(),
                        group_id: group_id.to_string(),
                        base_version,
                        schema_epoch: crate::document::DocumentSpec::user_settings().schema_epoch,
                        doc,
                        exclusions: Vec::new(),
                    },
                )
                .expect("a write at the current version is accepted")
        }

        pub fn set_schema_epoch(&self, group_id: &str, schema_epoch: u64) {
            if let Some(document) = self.state.lock().documents.get_mut(group_id) {
                document.head.schema_epoch = schema_epoch;
            }
        }

        fn request<T>(
            &self,
            identity: &Identity,
            respond: impl FnOnce(&mut BackendState) -> Result<T, ServerError>,
        ) -> Result<T, ServerError> {
            let mut state = self.state.lock();
            if identity.account_id != FAKE_ACCOUNT_ID {
                return Err(ServerError::Other(anyhow::anyhow!("not signed in")));
            }
            if state.unavailable {
                return Err(ServerError::Unavailable);
            }
            if !state.failures.is_empty() {
                return Err(ServerError::Other(anyhow::anyhow!(
                    state.failures.remove(0)
                )));
            }
            respond(&mut state)
        }
    }

    impl BackendState {
        fn group_of(&self, system_id: &str) -> Option<String> {
            let host = self.hosts.iter().find(|host| host.system_id == system_id)?;
            Some(host.group_id.clone())
        }

        fn remove_groups_without_hosts(&mut self) {
            let hosts = &self.hosts;
            self.documents
                .retain(|group_id, _| hosts.iter().any(|host| host.group_id == *group_id));
        }

        fn commit(
            &mut self,
            system_id: &str,
            body: UpdateSyncedSettingsBody,
        ) -> Result<u64, ServerError> {
            let body = through_json(&body)?;
            let document = self.documents.get_mut(&body.group_id);
            let head_version = document.as_ref().map(|document| document.head.version);
            if head_version != body.base_version {
                return Err(ServerError::Conflict);
            }
            let version = head_version.unwrap_or(0) + 1;
            let mut provenance = BTreeMap::new();
            record_provenance(
                document.as_ref().map(|document| &document.head),
                document.as_ref().map(|document| &document.head.doc),
                &body.doc,
                &mut Vec::new(),
                &SyncedSettingsPathProvenance {
                    version,
                    system_id: system_id.to_string(),
                },
                &mut provenance,
            );
            let head = SyncedSettings {
                version,
                schema_epoch: body.schema_epoch,
                doc: body.doc.clone(),
                provenance,
            };
            let revision = SyncedSettingsRevision {
                version,
                created_at: Timestamp(Default::default()),
                system_id: system_id.to_string(),
                schema_epoch: body.schema_epoch,
                doc: body.doc,
            };
            match document {
                Some(document) => {
                    document.head = head;
                    document.revisions.push(revision);
                    document
                        .revisions
                        .retain(|revision| revision.version + KEPT_REVISIONS > version);
                }
                None => {
                    self.documents.insert(
                        body.group_id,
                        FakeDocument {
                            head,
                            revisions: Vec::from([revision]),
                        },
                    );
                }
            }
            Ok(version)
        }
    }

    /// Like the cloud: every value that exists names the write that last changed it.
    fn record_provenance<'a>(
        previous_head: Option<&SyncedSettings>,
        previous: Option<&Value>,
        current: &'a Value,
        path: &mut Vec<&'a str>,
        change: &SyncedSettingsPathProvenance,
        provenance: &mut BTreeMap<String, SyncedSettingsPathProvenance>,
    ) {
        if let Value::Object(object) = current
            && (!object.is_empty() || path.is_empty())
        {
            for (key, value) in object {
                path.push(key);
                let previous = previous.and_then(|previous| previous.get(key));
                record_provenance(previous_head, previous, value, path, change, provenance);
                path.pop();
            }
            return;
        }
        let pointer = SyncPath::from_segments(path.iter().copied()).to_string();
        let entry = if previous == Some(current) {
            previous_head.and_then(|head| head.provenance.get(&pointer))
        } else {
            Some(change)
        };
        if let Some(entry) = entry {
            provenance.insert(pointer, entry.clone());
        }
    }

    pub struct FakeSettingsSyncServer {
        backend: Arc<FakeSettingsSyncBackend>,
        identity: Mutex<Option<Identity>>,
    }

    impl FakeSettingsSyncServer {
        pub fn new(backend: Arc<FakeSettingsSyncBackend>, system_id: &str) -> Arc<Self> {
            Arc::new(Self {
                backend,
                identity: Mutex::new(Some(Identity {
                    account_id: FAKE_ACCOUNT_ID,
                    system_id: system_id.to_string(),
                })),
            })
        }

        pub fn sign_out(&self) {
            *self.identity.lock() = None;
        }
    }

    #[async_trait]
    impl SettingsSyncServer for FakeSettingsSyncServer {
        fn identity(&self) -> Option<Identity> {
            self.identity.lock().clone()
        }

        async fn fetch(
            &self,
            identity: &Identity,
        ) -> Result<GetSyncedSettingsResponse, ServerError> {
            let response = self.backend.request(identity, |state| {
                state.fetch_count += 1;
                let group_id = state.group_of(&identity.system_id);
                let synced_settings = group_id
                    .as_ref()
                    .and_then(|group_id| state.documents.get(group_id))
                    .map(|document| document.head.clone());
                answer(&GetSyncedSettingsResponse {
                    group_id,
                    synced_settings,
                })
            });
            let race = self.backend.state.lock().after_fetch.take();
            if let Some(race) = race {
                race();
            }
            response
        }

        async fn push(
            &self,
            identity: &Identity,
            body: UpdateSyncedSettingsBody,
        ) -> Result<u64, ServerError> {
            let race = self.backend.state.lock().before_push.take();
            if let Some(race) = race {
                race(&self.backend);
            }
            self.backend.request(identity, |state| {
                if state.group_of(&identity.system_id).as_ref() != Some(&body.group_id) {
                    return Err(ServerError::GroupChanged);
                }
                state.pushes.push(body.clone());
                let version = state.commit(&identity.system_id, body)?;
                if std::mem::take(&mut state.loses_next_push_answer) {
                    return Err(ServerError::Other(anyhow::anyhow!(
                        "the connection was lost"
                    )));
                }
                Ok(version)
            })
        }

        async fn erase(
            &self,
            identity: &Identity,
            group_id: Option<&str>,
        ) -> Result<(), ServerError> {
            self.backend.request(identity, |state| {
                let Some(group_id) = group_id else {
                    state.hosts.clear();
                    state.documents.clear();
                    return Ok(());
                };
                if state.group_of(&identity.system_id).as_deref() != Some(group_id) {
                    return Err(ServerError::GroupChanged);
                }
                // Like the cloud: the hosts go to a new group, so that a write that was
                // merged from the erased document is refused.
                state.group_count += 1;
                let new_group_id = format!("group-{}", state.group_count);
                for host in &mut state.hosts {
                    if host.group_id == group_id {
                        host.group_id = new_group_id.clone();
                    }
                }
                state.documents.remove(group_id);
                Ok(())
            })
        }

        async fn list_hosts(
            &self,
            identity: &Identity,
        ) -> Result<Vec<SyncedSettingsHost>, ServerError> {
            self.backend
                .request(identity, |state| Ok(state.hosts.clone()))
        }

        async fn join_group(
            &self,
            identity: &Identity,
            label: String,
            group: SyncedSettingsGroupTarget,
        ) -> Result<SyncedSettingsHost, ServerError> {
            self.backend.request(identity, |state| {
                let group_id = match group {
                    SyncedSettingsGroupTarget::Existing { group_id } => {
                        if !state.hosts.iter().any(|host| host.group_id == group_id) {
                            return Err(ServerError::Rejected(String::from(
                                "The settings sync group was not found.",
                            )));
                        }
                        group_id
                    }
                    SyncedSettingsGroupTarget::New => {
                        state.group_count += 1;
                        format!("group-{}", state.group_count)
                    }
                };
                state
                    .hosts
                    .retain(|host| host.system_id != identity.system_id);
                let host = SyncedSettingsHost {
                    system_id: identity.system_id.clone(),
                    label,
                    group_id,
                    last_synced_at: None,
                };
                state.hosts.push(host.clone());
                state.remove_groups_without_hosts();
                Ok(host)
            })
        }

        async fn rename_host(&self, identity: &Identity, label: String) -> Result<(), ServerError> {
            self.backend.request(identity, |state| {
                let host = state
                    .hosts
                    .iter_mut()
                    .find(|host| host.system_id == identity.system_id)
                    .ok_or_else(|| {
                        ServerError::Rejected(String::from(
                            "The settings sync device was not found.",
                        ))
                    })?;
                host.label = label;
                Ok(())
            })
        }

        async fn remove_host(
            &self,
            identity: &Identity,
            host_system_id: &str,
        ) -> Result<(), ServerError> {
            self.backend.request(identity, |state| {
                state.hosts.retain(|host| host.system_id != host_system_id);
                state.remove_groups_without_hosts();
                Ok(())
            })
        }

        async fn list_history(
            &self,
            identity: &Identity,
        ) -> Result<ListSyncedSettingsHistoryResponse, ServerError> {
            self.backend.request(identity, |state| {
                let group_id = state.group_of(&identity.system_id);
                let revisions = group_id
                    .as_ref()
                    .and_then(|group_id| state.documents.get(group_id))
                    .into_iter()
                    .flat_map(|document| document.revisions.iter().rev())
                    .map(|revision| SyncedSettingsRevisionSummary {
                        version: revision.version,
                        created_at: revision.created_at,
                        system_id: revision.system_id.clone(),
                    })
                    .collect();
                Ok(ListSyncedSettingsHistoryResponse {
                    group_id,
                    revisions,
                })
            })
        }

        async fn get_revision(
            &self,
            identity: &Identity,
            version: u64,
        ) -> Result<GetSyncedSettingsRevisionResponse, ServerError> {
            self.backend.request(identity, |state| {
                let not_found = || {
                    ServerError::Rejected(String::from(
                        "The synced settings revision was not found.",
                    ))
                };
                let group_id = state.group_of(&identity.system_id).ok_or_else(not_found)?;
                let revision = state
                    .documents
                    .get(&group_id)
                    .and_then(|document| {
                        document
                            .revisions
                            .iter()
                            .find(|revision| revision.version == version)
                    })
                    .ok_or_else(not_found)?
                    .clone();
                answer(&GetSyncedSettingsRevisionResponse { group_id, revision })
            })
        }
    }

    /// A document that the cloud answers with was read from its store and is read again by
    /// the device.
    fn answer<T: Serialize + DeserializeOwned>(response: &T) -> Result<T, ServerError> {
        through_json(&through_json(response)?)
    }

    /// As JSON text and back, as for every hop of a document: a number can come back changed.
    fn through_json<T: Serialize + DeserializeOwned>(value: &T) -> Result<T, ServerError> {
        let text =
            serde_json::to_string(value).map_err(|error| ServerError::Other(error.into()))?;
        serde_json::from_str(&text).map_err(|error| ServerError::Other(error.into()))
    }
}
