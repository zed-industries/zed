mod llm_token;
mod websocket;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
pub use cloud_api_types::*;
use futures::AsyncReadExt as _;
use http_client::http::request;
use http_client::{
    AsyncBody, HttpClientWithUrl, HttpRequestExt, Json, Method, Request, Response, StatusCode, Url,
};
use parking_lot::RwLock;
use serde::de::DeserializeOwned;
use thiserror::Error;

pub use llm_token::LlmApiToken;

const SYNCED_SETTINGS_PATH: &str = "/client/synced_settings";
const SYNCED_SETTINGS_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

struct Credentials {
    user_id: u32,
    access_token: String,
}

#[derive(Clone, Copy)]
enum Authentication {
    Credentials,
    Session,
}

#[derive(Debug, Error)]
pub enum ClientApiError {
    /// 401 — credentials are invalid or expired.
    #[error("Unauthorized")]
    Unauthorized,
    /// No credentials have been set on the client.
    #[error("not signed in")]
    NotSignedIn,
    /// Connection-level failure: DNS, TCP, TLS, timeout, etc.
    /// The HTTP request never received a response.
    #[error("connection to {host} failed")]
    ConnectionFailed {
        host: String,
        #[source]
        source: anyhow::Error,
    },
    /// Server returned a non-success HTTP status (other than 401).
    #[error("{host} returned {status}")]
    ServerError {
        host: String,
        status: StatusCode,
        body: String,
    },
    /// Failed to read or parse the response body after a successful HTTP status.
    #[error("invalid response")]
    InvalidResponse(#[source] anyhow::Error),
    /// Failed to build the HTTP request (URL construction, serialization, etc.).
    /// This typically indicates a programming error.
    #[error("failed to build request")]
    RequestBuildFailed(#[source] anyhow::Error),
}

pub struct CloudApiClient {
    credentials: RwLock<Option<Credentials>>,
    http_client: Arc<HttpClientWithUrl>,
    authentication: Authentication,
}

impl CloudApiClient {
    pub fn new(http_client: Arc<HttpClientWithUrl>) -> Self {
        Self {
            credentials: RwLock::new(None),
            http_client,
            authentication: Authentication::Credentials,
        }
    }

    pub fn new_with_session_authentication(http_client: Arc<HttpClientWithUrl>) -> Self {
        Self {
            credentials: RwLock::new(None),
            http_client,
            authentication: Authentication::Session,
        }
    }

    pub fn has_credentials(&self) -> bool {
        self.credentials.read().is_some()
    }

    pub fn set_credentials(&self, user_id: u32, access_token: String) {
        *self.credentials.write() = Some(Credentials {
            user_id,
            access_token,
        });
    }

    pub fn user_id(&self) -> Option<u32> {
        self.credentials
            .read()
            .as_ref()
            .map(|credentials| credentials.user_id)
    }

    pub fn clear_credentials(&self) {
        *self.credentials.write() = None;
    }

    pub fn cloud_host(&self) -> String {
        self.http_client
            .build_zed_cloud_url("/")
            .ok()
            .and_then(|url| url.host_str().map(String::from))
            .unwrap_or_else(|| "cloud.zed.dev".into())
    }

    pub async fn get_authenticated_user(
        &self,
        system_id: Option<String>,
    ) -> Result<GetAuthenticatedUserResponse, ClientApiError> {
        let request_builder = Request::builder()
            .method(Method::GET)
            .uri(
                self.http_client
                    .build_zed_cloud_url("/client/users/me")
                    .map_err(ClientApiError::RequestBuildFailed)?
                    .as_ref(),
            )
            .when_some(system_id, |builder, system_id| {
                builder.header(ZED_SYSTEM_ID_HEADER_NAME, system_id)
            });

        self.send_authenticated_json_request(request_builder, AsyncBody::default())
            .await
    }

    async fn create_llm_token(
        &self,
        system_id: Option<String>,
        organization_id: OrganizationId,
    ) -> Result<CreateLlmTokenResponse, ClientApiError> {
        let request_builder = Request::builder()
            .method(Method::POST)
            .uri(
                self.http_client
                    .build_zed_cloud_url("/client/llm_tokens")
                    .map_err(ClientApiError::RequestBuildFailed)?
                    .as_ref(),
            )
            .when_some(system_id, |builder, system_id| {
                builder.header(ZED_SYSTEM_ID_HEADER_NAME, system_id)
            });

        self.send_authenticated_json_request(
            request_builder,
            Json(CreateLlmTokenBody { organization_id }),
        )
        .await
    }

    pub async fn update_system_settings(
        &self,
        system_id: String,
        body: UpdateSystemSettingsBody,
    ) -> Result<SystemSettings, ClientApiError> {
        let request_builder = Request::builder()
            .method(Method::PATCH)
            .uri(
                self.http_client
                    .build_zed_cloud_url("/client/system_settings")
                    .map_err(ClientApiError::RequestBuildFailed)?
                    .as_ref(),
            )
            .header(ZED_SYSTEM_ID_HEADER_NAME, system_id);

        self.send_authenticated_json_request(request_builder, Json(body))
            .await
    }

    pub async fn send_authenticated_json_request<T: DeserializeOwned>(
        &self,
        request_builder: request::Builder,
        body: impl Into<AsyncBody>,
    ) -> Result<T, ClientApiError> {
        let mut response = self
            .send_authenticated_request(request_builder, body)
            .await?;
        Self::read_response_json(&mut response).await
    }

    async fn send_authenticated_request(
        &self,
        request_builder: request::Builder,
        body: impl Into<AsyncBody>,
    ) -> Result<Response<AsyncBody>, ClientApiError> {
        self.send_request_as(None, request_builder, body).await
    }

    /// With `user_id`, fails with `NotSignedIn` unless the request goes out with the
    /// credentials of that account.
    async fn send_request_as(
        &self,
        user_id: Option<u32>,
        request_builder: request::Builder,
        body: impl Into<AsyncBody>,
    ) -> Result<Response<AsyncBody>, ClientApiError> {
        let request = if matches!(self.authentication, Authentication::Session) {
            build_request(request_builder, body, None)
                .map_err(ClientApiError::RequestBuildFailed)?
        } else {
            let credentials = self.credentials.read();
            let credentials = credentials
                .as_ref()
                .filter(|credentials| user_id.is_none_or(|user_id| user_id == credentials.user_id))
                .ok_or(ClientApiError::NotSignedIn)?;
            build_request(request_builder, body, Some(credentials))
                .map_err(ClientApiError::RequestBuildFailed)?
        };

        let host = self.cloud_host();
        let mut response = self.http_client.send(request).await.map_err(|source| {
            ClientApiError::ConnectionFailed {
                host: host.clone(),
                source,
            }
        })?;

        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }

        if status == StatusCode::UNAUTHORIZED {
            return Err(ClientApiError::Unauthorized);
        }

        let body = match Self::read_response_body(&mut response).await {
            Ok(body) => body,
            Err(error) => format!("failed to read response body: {error}"),
        };
        Err(ClientApiError::ServerError { host, status, body })
    }

    async fn read_response_json<T: DeserializeOwned>(
        response: &mut Response<AsyncBody>,
    ) -> Result<T, ClientApiError> {
        let body = Self::read_response_body(response).await?;
        serde_json::from_str(&body).map_err(|error| ClientApiError::InvalidResponse(error.into()))
    }

    async fn read_response_body(
        response: &mut Response<AsyncBody>,
    ) -> Result<String, ClientApiError> {
        let mut body = String::new();
        response
            .body_mut()
            .read_to_string(&mut body)
            .await
            .map_err(|error| ClientApiError::InvalidResponse(error.into()))?;
        Ok(body)
    }

    pub async fn get_synced_settings(
        &self,
        user_id: u32,
        system_id: &str,
        kind: &str,
    ) -> Result<GetSyncedSettingsResponse, ClientApiError> {
        let url = self.synced_settings_url(&[], &[("kind", kind)])?;
        self.send_synced_settings_request(
            user_id,
            system_id,
            Method::GET,
            url,
            AsyncBody::default(),
        )
        .await
    }

    pub async fn update_synced_settings(
        &self,
        user_id: u32,
        system_id: &str,
        body: UpdateSyncedSettingsBody,
    ) -> Result<UpdateSyncedSettingsResponse, ClientApiError> {
        let url = self.synced_settings_url(&[], &[])?;
        self.send_synced_settings_request(user_id, system_id, Method::PUT, url, Json(body))
            .await
    }

    /// Erases the documents of one group or, without a group, every group and host of the account.
    pub async fn erase_synced_settings(
        &self,
        user_id: u32,
        system_id: &str,
        group_id: Option<&str>,
    ) -> Result<(), ClientApiError> {
        let url = match group_id {
            Some(group_id) => {
                self.synced_settings_url(&[], &[("scope", "group"), ("group_id", group_id)])?
            }
            None => self.synced_settings_url(&[], &[("scope", "account")])?,
        };
        self.send_synced_settings_delete(user_id, system_id, url)
            .await
    }

    pub async fn list_synced_settings_hosts(
        &self,
        user_id: u32,
        system_id: &str,
    ) -> Result<ListSyncedSettingsHostsResponse, ClientApiError> {
        let url = self.synced_settings_url(&["hosts"], &[])?;
        self.send_synced_settings_request(
            user_id,
            system_id,
            Method::GET,
            url,
            AsyncBody::default(),
        )
        .await
    }

    pub async fn join_synced_settings_group(
        &self,
        user_id: u32,
        system_id: &str,
        body: JoinSyncedSettingsGroupBody,
    ) -> Result<JoinSyncedSettingsGroupResponse, ClientApiError> {
        let url = self.synced_settings_url(&["hosts", "current"], &[])?;
        self.send_synced_settings_request(user_id, system_id, Method::PUT, url, Json(body))
            .await
    }

    pub async fn update_synced_settings_host(
        &self,
        user_id: u32,
        system_id: &str,
        host_system_id: &str,
        body: UpdateSyncedSettingsHostBody,
    ) -> Result<UpdateSyncedSettingsHostResponse, ClientApiError> {
        let url = self.synced_settings_url(&["hosts", host_system_id], &[])?;
        self.send_synced_settings_request(user_id, system_id, Method::PATCH, url, Json(body))
            .await
    }

    pub async fn delete_synced_settings_host(
        &self,
        user_id: u32,
        system_id: &str,
        host_system_id: &str,
    ) -> Result<(), ClientApiError> {
        let url = self.synced_settings_url(&["hosts", host_system_id], &[])?;
        self.send_synced_settings_delete(user_id, system_id, url)
            .await
    }

    pub async fn list_synced_settings_history(
        &self,
        user_id: u32,
        system_id: &str,
        kind: &str,
    ) -> Result<ListSyncedSettingsHistoryResponse, ClientApiError> {
        let url = self.synced_settings_url(&["history"], &[("kind", kind)])?;
        self.send_synced_settings_request(
            user_id,
            system_id,
            Method::GET,
            url,
            AsyncBody::default(),
        )
        .await
    }

    pub async fn get_synced_settings_revision(
        &self,
        user_id: u32,
        system_id: &str,
        kind: &str,
        version: u64,
    ) -> Result<GetSyncedSettingsRevisionResponse, ClientApiError> {
        let version = version.to_string();
        let url = self.synced_settings_url(&["history", &version], &[("kind", kind)])?;
        self.send_synced_settings_request(
            user_id,
            system_id,
            Method::GET,
            url,
            AsyncBody::default(),
        )
        .await
    }

    fn synced_settings_url(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> Result<Url, ClientApiError> {
        let mut url = self
            .http_client
            .build_zed_cloud_url(SYNCED_SETTINGS_PATH)
            .map_err(ClientApiError::RequestBuildFailed)?;
        url.path_segments_mut()
            .map_err(|()| ClientApiError::RequestBuildFailed(anyhow!("invalid Zed Cloud URL")))?
            .extend(segments);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url)
    }

    async fn send_synced_settings_request<T: DeserializeOwned>(
        &self,
        user_id: u32,
        system_id: &str,
        method: Method,
        url: Url,
        body: impl Into<AsyncBody>,
    ) -> Result<T, ClientApiError> {
        let mut response = self
            .send_synced_settings(user_id, system_id, method, url, body)
            .await?;
        Self::read_response_json(&mut response).await
    }

    async fn send_synced_settings_delete(
        &self,
        user_id: u32,
        system_id: &str,
        url: Url,
    ) -> Result<(), ClientApiError> {
        self.send_synced_settings(
            user_id,
            system_id,
            Method::DELETE,
            url,
            AsyncBody::default(),
        )
        .await?;
        Ok(())
    }

    async fn send_synced_settings(
        &self,
        user_id: u32,
        system_id: &str,
        method: Method,
        url: Url,
        body: impl Into<AsyncBody>,
    ) -> Result<Response<AsyncBody>, ClientApiError> {
        let request_builder = Request::builder()
            .method(method)
            .uri(url.as_ref())
            .timeout(SYNCED_SETTINGS_REQUEST_TIMEOUT)
            .header(ZED_SYSTEM_ID_HEADER_NAME, system_id);
        self.send_request_as(Some(user_id), request_builder, body)
            .await
    }

    pub async fn validate_credentials(&self, user_id: u32, access_token: &str) -> Result<bool> {
        let request = build_request(
            Request::builder().method(Method::GET).uri(
                self.http_client
                    .build_zed_cloud_url("/client/users/me")?
                    .as_ref(),
            ),
            AsyncBody::default(),
            Some(&Credentials {
                user_id,
                access_token: access_token.into(),
            }),
        )?;

        let mut response = self.http_client.send(request).await?;

        if response.status().is_success() {
            Ok(true)
        } else {
            let mut body = String::new();
            response.body_mut().read_to_string(&mut body).await?;
            if response.status() == StatusCode::UNAUTHORIZED {
                Ok(false)
            } else {
                Err(anyhow!(
                    "Failed to get authenticated user.\nStatus: {:?}\nBody: {body}",
                    response.status()
                ))
            }
        }
    }

    pub async fn submit_agent_feedback(&self, body: SubmitAgentThreadFeedbackBody) -> Result<()> {
        let request = Request::builder().method(Method::POST).uri(
            self.http_client
                .build_zed_cloud_url("/client/feedback/agent_thread")?
                .as_ref(),
        );

        self.send_authenticated_request(request, AsyncBody::from(serde_json::to_string(&body)?))
            .await?;
        Ok(())
    }

    pub async fn submit_agent_feedback_comments(
        &self,
        body: SubmitAgentThreadFeedbackCommentsBody,
    ) -> Result<()> {
        let request = Request::builder().method(Method::POST).uri(
            self.http_client
                .build_zed_cloud_url("/client/feedback/agent_thread_comments")?
                .as_ref(),
        );

        self.send_authenticated_request(request, AsyncBody::from(serde_json::to_string(&body)?))
            .await?;
        Ok(())
    }

    pub async fn submit_edit_prediction_feedback(
        &self,
        body: SubmitEditPredictionFeedbackBody,
    ) -> Result<()> {
        let request = Request::builder().method(Method::POST).uri(
            self.http_client
                .build_zed_cloud_url("/client/feedback/edit_prediction")?
                .as_ref(),
        );

        self.send_authenticated_request(request, AsyncBody::from(serde_json::to_string(&body)?))
            .await?;
        Ok(())
    }
}

fn build_request(
    req: request::Builder,
    body: impl Into<AsyncBody>,
    credentials: Option<&Credentials>,
) -> Result<Request<AsyncBody>> {
    Ok(req
        .header("Content-Type", "application/json")
        .when_some(credentials, |request, credentials| {
            request.header(
                "Authorization",
                format!("{} {}", credentials.user_id, credentials.access_token),
            )
        })
        .body(body.into())?)
}

#[cfg(test)]
mod tests {
    use http_client::FakeHttpClient;
    use parking_lot::Mutex;
    use serde_json::json;

    use super::*;

    #[test]
    fn build_session_authenticated_request_without_authorization_header() -> Result<()> {
        let request = build_request(
            Request::builder().uri("https://cloud.zed.dev/client/users/me"),
            AsyncBody::default(),
            None,
        )?;

        assert_eq!(
            request
                .headers()
                .get("Content-Type")
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        assert!(!request.headers().contains_key("Authorization"));
        Ok(())
    }

    #[test]
    fn build_credentials_authenticated_request_with_authorization_header() -> Result<()> {
        let request = build_request(
            Request::builder().uri("https://cloud.zed.dev/client/users/me"),
            AsyncBody::default(),
            Some(&Credentials {
                user_id: 123,
                access_token: "token".into(),
            }),
        )?;

        assert_eq!(
            request
                .headers()
                .get("Authorization")
                .and_then(|value| value.to_str().ok()),
            Some("123 token")
        );
        Ok(())
    }

    #[test]
    fn synced_settings_requests_match_the_routes_of_the_cloud() -> Result<()> {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let http_client = FakeHttpClient::create({
            let requests = requests.clone();
            move |mut request| {
                let requests = requests.clone();
                async move {
                    let mut body = String::new();
                    request.body_mut().read_to_string(&mut body).await?;
                    let header = |name: &str| {
                        request
                            .headers()
                            .get(name)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string()
                    };
                    requests.lock().push((
                        format!("{} {}", request.method(), request.uri()),
                        header(ZED_SYSTEM_ID_HEADER_NAME),
                        header("Authorization"),
                        serde_json::from_str::<serde_json::Value>(&body).ok(),
                    ));
                    let host = json!({ "system_id": "s", "label": "l", "group_id": "g" });
                    let response = json!({
                        "version": 3,
                        "group_id": "g",
                        "hosts": [host],
                        "host": host,
                        "revisions": [],
                        "revision": {
                            "version": 3,
                            "created_at": "2026-01-01T00:00:00.000Z",
                            "system_id": "s",
                            "schema_epoch": 1,
                            "doc": {},
                        },
                    });
                    Ok(Response::builder()
                        .status(200)
                        .body(AsyncBody::from(response.to_string()))?)
                }
            }
        });
        let client = CloudApiClient::new(http_client);
        client.set_credentials(7, "token".to_string());

        futures::executor::block_on(async {
            let update = UpdateSyncedSettingsBody {
                kind: "settings".to_string(),
                group_id: "g".to_string(),
                base_version: None,
                schema_epoch: 1,
                doc: json!({ "theme": null }),
                exclusions: Vec::from(["/proxy".to_string()]),
                upload_id: Some("00000000-0000-0000-0000-000000000001".to_string()),
            };
            let join = JoinSyncedSettingsGroupBody {
                from_group_id: Some("f".to_string()),
                label: "desktop".to_string(),
                group: SyncedSettingsGroupTarget::Existing {
                    group_id: "g".to_string(),
                },
            };
            let rename = UpdateSyncedSettingsHostBody {
                label: "desk".to_string(),
            };
            client
                .get_synced_settings(7, "this device", "settings")
                .await?;
            client
                .update_synced_settings(7, "this device", update)
                .await?;
            client
                .erase_synced_settings(7, "this device", Some("g/1"))
                .await?;
            client.erase_synced_settings(7, "this device", None).await?;
            client.list_synced_settings_hosts(7, "this device").await?;
            client
                .join_synced_settings_group(7, "this device", join)
                .await?;
            client
                .update_synced_settings_host(7, "this device", "that device", rename)
                .await?;
            client
                .delete_synced_settings_host(7, "this device", "that/device")
                .await?;
            client
                .list_synced_settings_history(7, "this device", "settings")
                .await?;
            client
                .get_synced_settings_revision(7, "this device", "settings", 3)
                .await?;
            anyhow::Ok(())
        })?;

        let base = "http://test.example/client/synced_settings";
        let expected = [
            (format!("GET {base}?kind=settings"), None),
            (
                format!("PUT {base}"),
                Some(json!({
                    "kind": "settings",
                    "group_id": "g",
                    "base_version": null,
                    "schema_epoch": 1,
                    "doc": { "theme": null },
                    "exclusions": ["/proxy"],
                    "upload_id": "00000000-0000-0000-0000-000000000001",
                })),
            ),
            (format!("DELETE {base}?scope=group&group_id=g%2F1"), None),
            (format!("DELETE {base}?scope=account"), None),
            (format!("GET {base}/hosts"), None),
            (
                format!("PUT {base}/hosts/current"),
                Some(json!({
                    "from_group_id": "f",
                    "label": "desktop",
                    "group": { "type": "existing", "group_id": "g" },
                })),
            ),
            (
                format!("PATCH {base}/hosts/that%20device"),
                Some(json!({ "label": "desk" })),
            ),
            (format!("DELETE {base}/hosts/that%2Fdevice"), None),
            (format!("GET {base}/history?kind=settings"), None),
            (format!("GET {base}/history/3?kind=settings"), None),
        ]
        .map(|(request, body)| {
            (
                request,
                "this device".to_string(),
                "7 token".to_string(),
                body,
            )
        });
        assert_eq!(*requests.lock(), expected);

        let as_another_account =
            futures::executor::block_on(client.get_synced_settings(8, "this device", "settings"));
        assert_eq!(
            (
                matches!(as_another_account, Err(ClientApiError::NotSignedIn)),
                requests.lock().len()
            ),
            (true, expected.len()),
            "nothing is requested for an account that is not the one signed in"
        );
        Ok(())
    }
}
