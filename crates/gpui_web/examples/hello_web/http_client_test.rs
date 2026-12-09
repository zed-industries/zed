//! Exercises Fetch response-body contention between the browser and real workers.
//!
//! The browser harness supplies chunked Fetch streams while the production HTTP
//! client pumps them on the main thread and background workers consume them.

use futures::{AsyncReadExt as _, FutureExt as _};
use gpui::Platform as _;
use gpui_web::{FetchHttpClient, WebPlatform};
use http_client::{AsyncBody, HttpClient as _, HttpRequestExt as _, http::Request};
use std::{sync::Arc, time::Duration};
use wasm_bindgen::prelude::*;

fn main() {}

#[wasm_bindgen]
pub async fn test_worker_fetch(url: String) -> Result<(), JsValue> {
    let platform = WebPlatform::new(true);
    let client = Arc::new(FetchHttpClient::new(
        platform.foreground_executor().to_send(),
    ));
    let background = platform.background_executor();
    let main_thread = std::thread::current().id();
    let readers = (0..8).map(|_| {
        let client = client.clone();
        let url = url.clone();
        background.spawn(async move {
            anyhow::ensure!(
                std::thread::current().id() != main_thread,
                "response body must be read on a real worker"
            );
            let mut response = client.get(&url, Default::default(), true).await?;
            let mut bytes = Vec::new();
            response.body_mut().read_to_end(&mut bytes).await?;
            anyhow::ensure!(bytes.len() == 32768 * 3, "response did not reach EOF");
            for (index, chunk) in bytes.chunks_exact(3).enumerate() {
                let expected = [
                    (index % 251) as u8,
                    (index % 239) as u8,
                    (index % 227) as u8,
                ];
                anyhow::ensure!(chunk == expected, "response chunks must remain ordered");
            }
            anyhow::Ok(())
        })
    });
    futures::future::try_join_all(readers)
        .await
        .map(|_| ())
        .map_err(|error| JsValue::from_str(&error.to_string()))
}

#[wasm_bindgen]
pub async fn test_fetch_abort(url: String) -> Result<(), JsValue> {
    const REQUEST_TIMEOUT: Duration = Duration::from_millis(100);
    const TEST_DEADLINE: Duration = Duration::from_secs(5);

    let platform = WebPlatform::new(true);
    let client = FetchHttpClient::new(platform.foreground_executor().to_send());
    let background = platform.background_executor();
    let test = async {
        {
            let request = Request::get(format!("{url}/stalled-headers"))
                .timeout(REQUEST_TIMEOUT)
                .body(AsyncBody::empty())?;
            let sending = client.send(request).fuse();
            let deadline = background.timer(TEST_DEADLINE).fuse();
            futures::pin_mut!(sending, deadline);
            futures::select_biased! {
                result = sending => anyhow::ensure!(
                    result.is_err(),
                    "a request with stalled headers must fail"
                ),
                () = deadline => anyhow::bail!("a request with stalled headers outlived its timeout"),
            }
        }

        {
            let request = Request::get(format!("{url}/stalled-body"))
                .timeout(REQUEST_TIMEOUT)
                .body(AsyncBody::empty())?;
            let mut response = client.send(request).await?;
            let mut bytes = Vec::new();
            let error = {
                let reading = response.body_mut().read_to_end(&mut bytes).fuse();
                let deadline = background.timer(TEST_DEADLINE).fuse();
                futures::pin_mut!(reading, deadline);
                futures::select_biased! {
                    result = reading => match result {
                        Ok(_) => anyhow::bail!("a stalled response body must fail"),
                        Err(error) => error,
                    },
                    () = deadline => anyhow::bail!("a stalled response body outlived its timeout"),
                }
            };
            anyhow::ensure!(
                error.to_string().contains("TimeoutError"),
                "a stalled response body must fail with the timeout: {error}"
            );
            anyhow::ensure!(bytes == [1], "the chunk sent before the stall must be read");
        }

        {
            let request = Request::get(format!("{url}/dropped")).body(AsyncBody::empty())?;
            let sending = client.send(request).fuse();
            let fetch_started = background.timer(REQUEST_TIMEOUT).fuse();
            futures::pin_mut!(sending, fetch_started);
            futures::select_biased! {
                result = sending => anyhow::bail!(
                    "a request that never responds finished: {:?}",
                    result.map(|response| response.status())
                ),
                () = fetch_started => {}
            }
        }

        {
            let request =
                Request::get(format!("{url}/dropped-before-fetch")).body(AsyncBody::empty())?;
            let mut sending = client.send(request);
            anyhow::ensure!(
                futures::poll!(&mut sending).is_pending(),
                "a request must not finish before Fetch starts"
            );
        }

        // Lets the browser task observe both drops before the harness inspects them.
        background.timer(REQUEST_TIMEOUT).await;
        anyhow::Ok(())
    };
    test.await
        .map_err(|error| JsValue::from_str(&format!("{error:#}")))
}
