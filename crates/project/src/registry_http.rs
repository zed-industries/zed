use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, Result, anyhow};
use futures::AsyncReadExt;
use gpui::{BackgroundExecutor, FutureExt as _};
use http_client::{AsyncBody, HttpClient, StatusCode};

pub(crate) const REGISTRY_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const REGISTRY_REFRESH_INTERVAL: Duration = Duration::from_secs(60 * 60);

// Bound the full request lifecycle, including response body reads; the shared
// HTTP client only has a connect timeout.
pub(crate) async fn fetch_url_body(
    http_client: Arc<dyn HttpClient>,
    url: &str,
    timeout: Duration,
    executor: &BackgroundExecutor,
) -> Result<(StatusCode, Vec<u8>)> {
    async {
        let mut response = http_client
            .get(url, AsyncBody::default(), true)
            .await
            .with_context(|| format!("requesting {url}"))?;

        let status = response.status();
        let mut body = Vec::new();
        response
            .body_mut()
            .read_to_end(&mut body)
            .await
            .with_context(|| format!("reading response from {url}"))?;

        Ok((status, body))
    }
    .with_timeout(timeout, executor)
    .await
    .map_err(|_| anyhow!("timed out after {timeout:?} while fetching {url}"))?
}
