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

fn repository_search_providers(settings: &SettingsContent) -> Option<&[String]> {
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

/// A matching user list, even an empty one, still blocks future inherited changes.
pub fn can_reset_repository_search(settings: &SettingsContent, base_url: &str, cx: &App) -> bool {
    let Some(providers) = repository_search_providers(settings) else {
        return false;
    };
    let inherited = inherited_repository_search_providers(cx);
    repository_search_enabled(providers, base_url) != repository_search_enabled(inherited, base_url)
        || same_provider_set(providers, inherited)
}

/// `None` resets just this provider. An explicit opt-out can leave an empty list.
pub fn set_repository_search_enabled(
    settings: &mut SettingsContent,
    base_url: &str,
    enabled: Option<bool>,
    cx: &App,
) {
    let inherited = inherited_repository_search_providers(cx);
    let user = &mut settings
        .git
        .get_or_insert_default()
        .repository_search_providers;
    let providers = user.get_or_insert_with(|| inherited.to_vec());
    providers.retain(|url| !same_provider_url(url, base_url));
    if enabled.unwrap_or_else(|| repository_search_enabled(inherited, base_url)) {
        providers.push(base_url.to_owned());
    }

    // Once the last override is reset, follow future changes to the inherited list.
    if enabled.is_none() && same_provider_set(providers, inherited) {
        *user = None;
    }
}

fn same_provider_set(left: &[String], right: &[String]) -> bool {
    left.iter().all(|url| repository_search_enabled(right, url))
        && right.iter().all(|url| repository_search_enabled(left, url))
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
        set_repository_search_enabled(&mut settings, GITLAB_PUBLIC_BASE_URL, Some(true), cx);
        assert_eq!(
            repository_search_providers(&settings).unwrap(),
            ["https://github.com", GITLAB_PUBLIC_BASE_URL]
        );
        set_repository_search_enabled(&mut settings, GITLAB_PUBLIC_BASE_URL, None, cx);
        assert!(repository_search_providers(&settings).is_none());

        // An explicit opt-out masks the inherited provider until reset.
        set_repository_search_enabled(&mut settings, GITHUB_PUBLIC_BASE_URL, Some(false), cx);
        assert!(repository_search_providers(&settings).unwrap().is_empty());
        set_repository_search_enabled(&mut settings, GITHUB_PUBLIC_BASE_URL, None, cx);
        assert!(repository_search_providers(&settings).is_none());
        set_repository_search_enabled(&mut settings, GITHUB_PUBLIC_BASE_URL, Some(false), cx);
        set_repository_search_enabled(&mut settings, GITLAB_PUBLIC_BASE_URL, Some(true), cx);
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
        set_repository_search_enabled(&mut settings, GITHUB_PUBLIC_BASE_URL, Some(false), cx);
        let providers =
            repository_search_providers(&settings).expect("GitLab should still be enabled");
        assert_eq!(providers, ["https://gitlab.com"]);
        assert!(!repository_search_enabled(
            providers,
            GITHUB_PUBLIC_BASE_URL
        ));
        assert!(repository_search_enabled(providers, GITLAB_PUBLIC_BASE_URL));

        set_repository_search_enabled(&mut settings, GITLAB_PUBLIC_BASE_URL, Some(true), cx);
        set_repository_search_enabled(&mut settings, GITHUB_PUBLIC_BASE_URL, Some(true), cx);
        set_repository_search_enabled(&mut settings, GITHUB_PUBLIC_BASE_URL, None, cx);
        assert_eq!(
            repository_search_providers(&settings).unwrap(),
            [GITLAB_PUBLIC_BASE_URL]
        );
        assert!(!can_reset_repository_search(
            &settings,
            GITHUB_PUBLIC_BASE_URL,
            cx
        ));
        assert!(can_reset_repository_search(
            &settings,
            GITLAB_PUBLIC_BASE_URL,
            cx
        ));
        set_repository_search_enabled(&mut settings, GITHUB_PUBLIC_BASE_URL, Some(true), cx);
        let providers =
            repository_search_providers(&settings).expect("both providers should be enabled");
        assert_eq!(providers, [GITLAB_PUBLIC_BASE_URL, GITHUB_PUBLIC_BASE_URL]);
        assert!(repository_search_enabled(providers, "https://github.com"));
    }
}
