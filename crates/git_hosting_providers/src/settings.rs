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

/// Returns the source that prevents edits to user settings from changing repository search.
pub fn repository_search_override(cx: &App) -> Option<&'static str> {
    let overrides_search = |settings: &SettingsContent| {
        settings
            .git
            .as_ref()
            .is_some_and(|git| git.repository_search_providers.is_some())
    };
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

pub fn set_repository_search_enabled(
    settings: &mut SettingsContent,
    base_url: &str,
    enabled: bool,
    cx: &App,
) {
    let providers = settings
        .git
        .get_or_insert_default()
        .repository_search_providers
        .get_or_insert_with(|| {
            // Writing a user list replaces the inherited list in its entirety.
            cx.global::<SettingsStore>()
                .merged_settings()
                .git
                .as_ref()
                .and_then(|git| git.repository_search_providers.clone())
                .unwrap_or_default()
        });
    providers.retain(|url| !same_provider_url(url, base_url));
    if enabled {
        providers.push(base_url.to_owned());
    }
}

fn same_provider_url(left: &str, right: &str) -> bool {
    left.trim_end_matches('/') == right.trim_end_matches('/')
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
        set_repository_search_enabled(&mut settings, GITLAB_PUBLIC_BASE_URL, true, cx);
        assert_eq!(
            settings.git.unwrap().repository_search_providers.unwrap(),
            ["https://github.com", GITLAB_PUBLIC_BASE_URL]
        );
    }

    #[gpui::test]
    fn repository_search_toggles_preserve_other_providers(cx: &mut App) {
        let mut settings = SettingsContent::default();
        let git = settings.git.get_or_insert_default();
        git.repository_search_providers = Some(vec![
            "https://github.com".into(),
            "https://gitlab.com".into(),
            GITHUB_PUBLIC_BASE_URL.into(),
        ]);
        set_repository_search_enabled(&mut settings, GITHUB_PUBLIC_BASE_URL, false, cx);
        let providers = settings
            .git
            .as_ref()
            .and_then(|git| git.repository_search_providers.as_deref())
            .expect("GitLab should still be enabled");
        assert_eq!(providers, ["https://gitlab.com"]);
        assert!(!repository_search_enabled(
            providers,
            GITHUB_PUBLIC_BASE_URL
        ));
        assert!(repository_search_enabled(providers, GITLAB_PUBLIC_BASE_URL));

        set_repository_search_enabled(&mut settings, GITLAB_PUBLIC_BASE_URL, true, cx);
        set_repository_search_enabled(&mut settings, GITHUB_PUBLIC_BASE_URL, true, cx);
        let providers = settings
            .git
            .and_then(|git| git.repository_search_providers)
            .expect("both providers should be enabled");
        assert_eq!(providers, [GITLAB_PUBLIC_BASE_URL, GITHUB_PUBLIC_BASE_URL]);
        assert!(repository_search_enabled(&providers, "https://github.com"));
    }
}
