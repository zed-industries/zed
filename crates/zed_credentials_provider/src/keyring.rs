//! Keep the Secret Service layout used before GPUI #796.
//!
//! GPUI now searches by `credential-key`, but installed Zed versions use `url`
//! and the item label. Both must see the same item, including after sign-out.

use anyhow::{Context as _, Result};
use credentials_provider::CredentialsProvider;
use futures::{FutureExt as _, future::LocalBoxFuture};
use gpui::{AppContext as _, AsyncApp};
use oo7::Keyring;

const LABEL: &str = "zed-github-account";

pub(super) struct KeyringCredentialsProvider;

async fn open() -> Result<Keyring> {
    let keyring = Keyring::new().await?;
    keyring.unlock().await?;
    Ok(keyring)
}

async fn find(keyring: &Keyring, url: &str) -> Result<Option<oo7::Item>> {
    for item in keyring.search_items(&[("url", url)]).await? {
        if item.label().await.is_ok_and(|label| label == LABEL) {
            return Ok(Some(item));
        }
    }
    Ok(None)
}

async fn write(keyring: &Keyring, url: &str, username: &str, password: Vec<u8>) -> Result<()> {
    keyring
        .create_item(
            LABEL,
            &[("url", url), ("username", username)],
            password,
            true,
        )
        .await?;
    Ok(())
}

async fn delete(keyring: &Keyring, url: &str) -> Result<()> {
    if let Some(item) = find(keyring, url).await? {
        item.delete().await?;
    }
    Ok(())
}

impl CredentialsProvider for KeyringCredentialsProvider {
    fn read_credentials<'a>(
        &'a self,
        url: &'a str,
        cx: &'a AsyncApp,
    ) -> LocalBoxFuture<'a, Result<Option<(String, Vec<u8>)>>> {
        let url = url.to_owned();
        cx.background_spawn(async move {
            let Some(item) = find(&open().await?, &url).await? else {
                return Ok(None);
            };
            let username = item
                .attributes()
                .await?
                .remove("username")
                .context("missing keyring username")?;
            item.unlock().await?;
            Ok(Some((username, item.secret().await?.to_vec())))
        })
        .boxed_local()
    }

    fn write_credentials<'a>(
        &'a self,
        url: &'a str,
        username: &'a str,
        password: &'a [u8],
        cx: &'a AsyncApp,
    ) -> LocalBoxFuture<'a, Result<()>> {
        let url = url.to_owned();
        let username = username.to_owned();
        let password = password.to_vec();
        cx.background_spawn(async move { write(&open().await?, &url, &username, password).await })
            .boxed_local()
    }

    fn delete_credentials<'a>(
        &'a self,
        url: &'a str,
        cx: &'a AsyncApp,
    ) -> LocalBoxFuture<'a, Result<()>> {
        let url = url.to_owned();
        cx.background_spawn(async move { delete(&open().await?, &url).await })
            .boxed_local()
    }
}

#[test]
fn previous_and_current_builds_share_the_same_item() -> Result<()> {
    futures::executor::block_on(async {
        let directory = tempfile::tempdir()?;
        let keyring = Keyring::sandboxed_with_path(
            directory.path().join("test.keyring"),
            oo7::Secret::from(vec![1; 32]),
        )
        .await?;
        let url = "https://zed.dev";
        let attributes = [("url", url), ("username", "42")];
        keyring
            .create_item(
                "unrelated",
                &[("url", url), ("username", "7")],
                "other",
                true,
            )
            .await?;
        keyring
            .create_item("zed-github-account", &attributes, "old", true)
            .await?;
        let item = find(&keyring, url)
            .await?
            .context("missing previous entry")?;
        assert_eq!(item.secret().await?.to_vec(), b"old");
        write(&keyring, url, "42", b"new".to_vec()).await?;
        let items = keyring.search_items(&attributes).await?;
        let [item] = items.as_slice() else {
            anyhow::bail!("expected a single shared credential");
        };
        assert_eq!(item.label().await?, "zed-github-account");
        assert_eq!(item.secret().await?.to_vec(), b"new");
        delete(&keyring, url).await?;
        assert!(find(&keyring, url).await?.is_none());
        let remaining = keyring.search_items(&[("url", url)]).await?;
        let [other] = remaining.as_slice() else {
            anyhow::bail!("expected only the unrelated item");
        };
        assert_eq!(other.label().await?, "unrelated");
        Ok(())
    })
}
