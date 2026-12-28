use std::sync::Arc;

use git::GitHostingProviderRegistry;
use gpui::App;
use settings::{
    GitHostingProviderConfig, GitHostingProviderKind, ProfileBase, RegisterSetting, Settings,
    SettingsContent, SettingsFile, SettingsStore, UserSettingsContentExt as _,
};
use url::Url;
use util::ResultExt as _;

use crate::{Bitbucket, Forgejo, Gerrit, Gitea, Github, Gitiles, Gitlab, SourceHut, Tangled};

pub(crate) fn init(cx: &mut App) {
    init_git_hosting_provider_settings(cx);
}

pub fn repository_search_enabled(providers: &[String], base_url: &str) -> bool {
    providers.iter().any(|url| same_provider_url(url, base_url))
}

pub fn repository_search_providers(settings: &SettingsContent) -> Option<&[String]> {
    settings
        .git
        .as_ref()?
        .repository_search_providers
        .as_deref()
}

/// Returns the source that prevents edits to user settings from changing repository search.
pub fn repository_search_override(cx: &App) -> Option<&'static str> {
    let overrides_search =
        |settings: &SettingsContent| repository_search_providers(settings).is_some();
    let store = cx.global::<SettingsStore>();
    if store
        .get_content_for_file(SettingsFile::Server)
        .is_some_and(overrides_search)
    {
        return Some("server settings");
    }
    let user = store.raw_user_settings()?;
    if let Some(profile) = user.for_profile(cx)
        && (profile.base == ProfileBase::Default || overrides_search(&profile.settings))
    {
        return Some("the active profile");
    }
    if user.for_os().is_some_and(overrides_search) {
        return Some(std::env::consts::OS);
    }
    if user.for_release_channel().is_some_and(overrides_search) {
        return Some("release channel settings");
    }
    None
}

/// A user list replaces the whole inherited list. The write runs asynchronously,
/// so a profile or other override active at write time must never seed it.
fn inherited_repository_search_providers(cx: &App) -> &[String] {
    let store = cx.global::<SettingsStore>();
    [SettingsFile::Global, SettingsFile::Default]
        .into_iter()
        .find_map(|file| repository_search_providers(store.get_content_for_file(file)?))
        .unwrap_or_default()
}

pub fn toggle_repository_search_provider(
    settings: &mut SettingsContent,
    base_url: &str,
    was_checked: bool,
    cx: &App,
) {
    // Check before creating an override. A stale click must leave inheritance intact.
    let inherited = inherited_repository_search_providers(cx);
    let providers = repository_search_providers(settings).unwrap_or(inherited);
    let enabled = repository_search_enabled(providers, base_url);
    if enabled != was_checked {
        return;
    }
    let providers = settings
        .git
        .get_or_insert_default()
        .repository_search_providers
        .get_or_insert_with(|| inherited.to_vec());
    if enabled {
        providers.retain(|url| !same_provider_url(url, base_url));
    } else {
        providers.push(base_url.to_owned());
    }
}

fn same_provider_url(left: &str, right: &str) -> bool {
    left.strip_suffix('/').unwrap_or(left) == right.strip_suffix('/').unwrap_or(right)
}

fn init_git_hosting_provider_settings(cx: &mut App) {
    update_git_hosting_providers_from_settings(cx);

    cx.observe_global::<SettingsStore>(update_git_hosting_providers_from_settings)
        .detach();
}

fn update_git_hosting_providers_from_settings(cx: &mut App) {
    let settings_store = cx.global::<SettingsStore>();
    let settings = GitHostingProviderSettings::get_global(cx);
    let provider_registry = GitHostingProviderRegistry::global(cx);

    let local_values: Vec<GitHostingProviderConfig> = settings_store
        .get_all_locals::<GitHostingProviderSettings>()
        .into_iter()
        .flat_map(|(_, _, providers)| providers.git_hosting_providers.clone())
        .collect();

    let iter = settings
        .git_hosting_providers
        .clone()
        .into_iter()
        .chain(local_values)
        .filter_map(|provider| {
            let url = Url::parse(&provider.base_url).log_err()?;

            Some(match provider.provider {
                GitHostingProviderKind::Bitbucket => {
                    Arc::new(Bitbucket::new(&provider.name, url)) as _
                }
                GitHostingProviderKind::Github => Arc::new(Github::new(&provider.name, url)) as _,
                GitHostingProviderKind::Gitlab => Arc::new(Gitlab::new(&provider.name, url)) as _,
                GitHostingProviderKind::Gitea => Arc::new(Gitea::new(&provider.name, url)) as _,
                GitHostingProviderKind::Forgejo => Arc::new(Forgejo::new(&provider.name, url)) as _,
                GitHostingProviderKind::Gerrit => Arc::new(Gerrit::new(&provider.name, url)) as _,
                GitHostingProviderKind::SourceHut => {
                    Arc::new(SourceHut::new(&provider.name, url)) as _
                }
                GitHostingProviderKind::Tangled => Arc::new(Tangled::new(&provider.name, url)) as _,
                GitHostingProviderKind::Gitiles => Arc::new(Gitiles::new(&provider.name, url)) as _,
            })
        });

    provider_registry.set_setting_providers(iter);
}

#[derive(Debug, Clone, RegisterSetting)]
pub struct GitHostingProviderSettings {
    pub git_hosting_providers: Vec<GitHostingProviderConfig>,
}

impl Settings for GitHostingProviderSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            git_hosting_providers: content
                .project
                .git_hosting_providers
                .clone()
                .unwrap()
                .into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GITHUB_PUBLIC_BASE_URL, GITLAB_PUBLIC_BASE_URL};

    #[gpui::test]
    async fn repository_search_write_does_not_copy_a_newly_active_profile(
        cx: &mut gpui::TestAppContext,
    ) {
        use fs::{FakeFs, Fs as _};
        use settings::ActiveSettingsProfileName;

        let fs = FakeFs::new(cx.background_executor.clone());
        let path = paths::settings_file();
        fs.create_dir(path.parent().unwrap()).await.unwrap();
        let user = serde_json::json!({
            "profiles": {"Work": {"settings": {
                "git": {"repository_search_providers": [GITHUB_PUBLIC_BASE_URL]}
            }}}
        })
        .to_string();
        fs.insert_file(path, user.as_bytes().to_vec()).await;
        let finished = cx.update(|cx| {
            settings::init(cx);
            SettingsStore::update(cx, |store, cx| {
                store.set_user_settings(&user, cx).unwrap();
            });
            let store = cx.global::<SettingsStore>();
            let finished = store.update_settings_file_with_completion(fs, |settings, cx| {
                assert_eq!(repository_search_override(cx), Some("the active profile"));
                toggle_repository_search_provider(settings, GITLAB_PUBLIC_BASE_URL, false, cx);
            });
            cx.set_global(ActiveSettingsProfileName("Work".into()));
            finished
        });
        finished.await.unwrap().unwrap();
        cx.update(|cx| cx.set_global(ActiveSettingsProfileName(String::new())));
        cx.update(|cx| {
            let settings = cx.global::<SettingsStore>().merged_settings();
            assert_eq!(
                repository_search_providers(settings).unwrap(),
                [GITLAB_PUBLIC_BASE_URL]
            );
        });
    }

    #[gpui::test]
    fn repository_search_toggles_preserve_inherited_providers(cx: &mut App) {
        let mut store = SettingsStore::new(cx, &settings::default_settings());
        store
            .set_global_settings(
                r#"{"git":{"repository_search_providers":["https://github.com"]}}"#,
                cx,
            )
            .unwrap();
        cx.set_global(store);
        let mut settings = SettingsContent::default();
        // Another edit removed the user list while the menu still showed GitLab checked.
        toggle_repository_search_provider(&mut settings, GITLAB_PUBLIC_BASE_URL, true, cx);
        assert_eq!(repository_search_providers(&settings), None);

        toggle_repository_search_provider(&mut settings, GITLAB_PUBLIC_BASE_URL, false, cx);
        assert_eq!(
            repository_search_providers(&settings).unwrap(),
            ["https://github.com", GITLAB_PUBLIC_BASE_URL]
        );

        // An explicit empty list must still override the inherited providers.
        toggle_repository_search_provider(&mut settings, GITHUB_PUBLIC_BASE_URL, true, cx);
        toggle_repository_search_provider(&mut settings, GITLAB_PUBLIC_BASE_URL, true, cx);
        assert!(repository_search_providers(&settings).unwrap().is_empty());
        toggle_repository_search_provider(&mut settings, GITLAB_PUBLIC_BASE_URL, false, cx);
        assert_eq!(
            repository_search_providers(&settings).unwrap(),
            [GITLAB_PUBLIC_BASE_URL]
        );
    }

    #[test]
    fn repository_search_requires_the_public_root() {
        assert!(!repository_search_enabled(
            &["https://github.com//".into()],
            GITHUB_PUBLIC_BASE_URL
        ));
    }

    #[gpui::test]
    fn repository_search_toggles_preserve_other_providers(cx: &mut App) {
        settings::init(cx);
        let mut settings = SettingsContent::default();
        let git = settings.git.get_or_insert_default();
        git.repository_search_providers = Some(vec![
            "https://github.com".into(),
            "https://gitlab.com".into(),
            GITHUB_PUBLIC_BASE_URL.into(),
        ]);
        toggle_repository_search_provider(&mut settings, GITHUB_PUBLIC_BASE_URL, true, cx);
        let providers =
            repository_search_providers(&settings).expect("GitLab should still be enabled");
        assert_eq!(providers, ["https://gitlab.com"]);
        assert!(!repository_search_enabled(
            providers,
            GITHUB_PUBLIC_BASE_URL
        ));
        assert!(repository_search_enabled(providers, GITLAB_PUBLIC_BASE_URL));

        toggle_repository_search_provider(&mut settings, GITHUB_PUBLIC_BASE_URL, false, cx);
        let providers =
            repository_search_providers(&settings).expect("both providers should be enabled");
        assert_eq!(providers, ["https://gitlab.com", GITHUB_PUBLIC_BASE_URL]);
        assert!(repository_search_enabled(providers, "https://github.com"));
    }
}
