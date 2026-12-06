use gpui::Application;
use std::sync::Arc;

#[cfg(target_family = "wasm")]
pub fn with_client(app: Application) -> Application {
    let client = gpui_web::FetchHttpClient::new(app.foreground_executor().to_send());
    app.with_http_client(Arc::new(client))
}

#[cfg(not(target_family = "wasm"))]
const IMAGES: &[(&str, &str, &[u8])] = &[
    (
        "icon.png",
        "image/png",
        include_bytes!("../image/app-icon.png"),
    ),
    (
        "colors.svg",
        "image/svg+xml",
        include_bytes!("../image/color.svg"),
    ),
    (
        "arrow.svg",
        "image/svg+xml",
        include_bytes!("../image/arrow_circle.svg"),
    ),
    (
        "oriented.jpg",
        "image/jpeg",
        include_bytes!("../image/exif-orientation-rotate-180.jpg"),
    ),
];

#[cfg(not(target_family = "wasm"))]
pub fn fixture_url(id: usize) -> String {
    let (name, _, _) = IMAGES[id % IMAGES.len()];
    // Keep cache entries distinct even when they serve the same fixture.
    format!("https://images.example/{name}?id={id}")
}

#[cfg(not(target_family = "wasm"))]
fn fixture_client() -> Arc<dyn http_client::HttpClient> {
    use http_client::{AsyncBody, FakeHttpClient, Response, StatusCode};

    FakeHttpClient::create(|request| async move {
        let uri = request.uri();
        if uri.host() == Some("images.example")
            && let Some((_, content_type, bytes)) = IMAGES
                .iter()
                .find(|(name, _, _)| uri.path().strip_prefix('/') == Some(*name))
        {
            return Ok(Response::builder()
                .header("content-type", *content_type)
                .body(AsyncBody::from(*bytes))?);
        }
        Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(AsyncBody::empty())?)
    })
}

#[cfg(not(target_family = "wasm"))]
pub fn with_client(app: Application) -> Application {
    app.with_http_client(fixture_client())
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn fixture_urls_are_distinct_cache_keys_for_bundled_images() -> anyhow::Result<()> {
    use futures::AsyncReadExt as _;

    let client = fixture_client();
    futures::executor::block_on(async {
        for (id, (_, content_type, expected)) in IMAGES.iter().enumerate() {
            let url = fixture_url(id);
            assert_ne!(url, fixture_url(id + IMAGES.len()));
            let mut response = client.get(&url, ().into(), true).await?;
            assert!(response.status().is_success());
            assert_eq!(response.headers()["content-type"], *content_type);
            let mut bytes = Vec::new();
            response.body_mut().read_to_end(&mut bytes).await?;
            assert_eq!(bytes.as_slice(), *expected);
        }
        let missing = client
            .get("https://images.example/missing", ().into(), true)
            .await?;
        assert_eq!(missing.status(), http_client::StatusCode::NOT_FOUND);
        Ok(())
    })
}
