use collections::{HashMap, HashSet, IndexMap};
use fuzzy_nucleo::{Case, StringMatch, StringMatchCandidate, StringMatchOptions, match_strings};
use git::{RepositorySearchResult, RepositorySearchResults};
use gpui::SharedString;

const MAX_RESULTS_PER_PROVIDER: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CloneSuggestion {
    pub(crate) repo: RepositorySearchResult,
    pub(crate) provider: Option<Provider>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Provider {
    pub(crate) name: SharedString,
    pub(crate) url: SharedString,
}

/// Results for one provider in the current picker.
pub(crate) struct SearchCache {
    provider: Provider,
    searches: IndexMap<String, RepositorySearchResults>,
}

impl SearchCache {
    pub(crate) fn new(name: &str, url: &str) -> Self {
        Self {
            provider: Provider {
                name: name.into(),
                url: url.into(),
            },
            searches: IndexMap::default(),
        }
    }

    pub(crate) fn insert(&mut self, query: &str, results: RepositorySearchResults) {
        self.searches.insert(query.to_lowercase(), results);
    }

    /// Only a complete exact hit can skip the request. Show partial results
    /// while retrying the query or filtering a broader search.
    pub(crate) fn append_matches(
        &self,
        query: &str,
        suggestions: &mut Vec<CloneSuggestion>,
    ) -> bool {
        let key = query.to_lowercase();
        let suggestion = |repo: &RepositorySearchResult| CloneSuggestion {
            repo: repo.clone(),
            provider: Some(self.provider.clone()),
        };
        let exact = self.searches.get(&key);
        if let Some(search) = exact {
            append_unique(suggestions, search.items.iter().map(suggestion));
        }

        // Reuse matching titles as the user types or backspaces. Description
        // matches from another query do not necessarily match the new text.
        let mut related = Vec::new();
        let candidates = self.searches.iter().rev().filter_map(|(previous, search)| {
            (previous != &key && (key.starts_with(previous) || previous.starts_with(&key)))
                .then_some(&search.items)
        });
        append_unique(&mut related, candidates.flatten().map(suggestion));
        if !related.is_empty() {
            let matches = title_matches(&related, query);
            append_unique(
                suggestions,
                matches.into_iter().map(|m| related[m.candidate_id].clone()),
            );
        }
        exact.is_some_and(|search| !search.incomplete)
    }
}

pub(crate) fn for_input(input: &str) -> Vec<CloneSuggestion> {
    if input.trim().is_empty() {
        Vec::new()
    } else {
        vec![entered_repository(input)]
    }
}

pub(crate) fn is_search_query(query: &str) -> bool {
    !query.is_empty() && !is_explicit_remote(query) && !is_explicit_local_path(query)
}

pub(crate) fn should_search_providers(query: &str) -> bool {
    query.chars().nth(2).is_some() && is_search_query(query)
}

pub(crate) fn append_unique(
    suggestions: &mut Vec<CloneSuggestion>,
    new_suggestions: impl IntoIterator<Item = CloneSuggestion>,
) {
    let mut seen = suggestions
        .iter()
        .map(|item| item.repo.clone_url.clone())
        .collect::<HashSet<_>>();
    suggestions.extend(
        new_suggestions
            .into_iter()
            .filter(|item| seen.insert(item.repo.clone_url.clone())),
    );
}

fn title_matches(suggestions: &[CloneSuggestion], query: &str) -> Vec<StringMatch> {
    let candidates = suggestions
        .iter()
        .enumerate()
        .filter(|(_, item)| item.provider.is_some())
        .map(|(index, item)| StringMatchCandidate::new(index, item.repo.name.clone()))
        .collect::<Vec<_>>();
    match_strings(
        &candidates,
        query,
        StringMatchOptions {
            case: Case::Ignore,
            ..Default::default()
        },
    )
}

pub(crate) fn rank(
    suggestions: &mut Vec<CloneSuggestion>,
    query: &str,
    selected_repo_url: Option<&SharedString>,
) {
    if suggestions.iter().all(|item| item.provider.is_none()) {
        return;
    }

    // A slash fixes the namespace. A fuzzy match must not change the owner.
    let namespace = query
        .rfind('/')
        .map(|slash| &query[..=slash])
        .filter(|_| !query.contains(char::is_whitespace));
    if let Some(namespace) = namespace {
        suggestions.retain(|item| {
            item.provider.is_none()
                || item
                    .repo
                    .name
                    .get(..namespace.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(namespace))
        });
    }

    let fuzzy_ranks = title_matches(suggestions, query)
        .into_iter()
        .enumerate()
        .map(|(rank, matched)| (matched.string, rank))
        .collect::<HashMap<_, _>>();

    // Providers can match just the owner or description, even for a path query.
    if namespace.is_some() {
        suggestions
            .retain(|item| item.provider.is_none() || fuzzy_ranks.contains_key(&item.repo.name));
    }

    // Prefer literal repository names and paths. Keep provider order for ties.
    let query = query.to_lowercase();
    suggestions.sort_by_cached_key(|item| {
        if item.provider.is_none() {
            return (5, 0);
        }
        let path = item.repo.name.to_lowercase();
        let name = path
            .rsplit_once('/')
            .map_or(path.as_str(), |(_, name)| name);
        if path == query || name == query {
            (0, 0)
        } else if name.starts_with(&query) {
            (1, name.len())
        } else if path.starts_with(&query) {
            (2, path.len())
        } else if path.contains(&query) {
            (3, path.len())
        } else {
            (
                4,
                fuzzy_ranks
                    .get(&item.repo.name)
                    .copied()
                    .unwrap_or(usize::MAX),
            )
        }
    });

    // Reserve a slot for an explicit selection even if new results outrank it.
    let mut counts = HashMap::default();
    if let Some(selected) = selected_repo_url
        && let Some(provider) = suggestions
            .iter()
            .find(|item| &item.repo.clone_url == selected)
            .and_then(|item| item.provider.as_ref())
    {
        counts.insert(provider.clone(), 1);
    }
    suggestions.retain(|item| {
        let Some(provider) = &item.provider else {
            return true;
        };
        if selected_repo_url == Some(&item.repo.clone_url) {
            return true;
        }
        let count = counts.entry(provider.clone()).or_insert(0);
        *count += 1;
        *count <= MAX_RESULTS_PER_PROVIDER
    });
}

fn entered_repository(input: &str) -> CloneSuggestion {
    let clone_url = SharedString::new(input);
    CloneSuggestion {
        repo: RepositorySearchResult {
            name: SharedString::new_static("Clone entered repository"),
            detail: clone_url.clone(),
            clone_url,
        },
        provider: None,
    }
}

fn is_explicit_local_path(input: &str) -> bool {
    input.starts_with('~')
        || input.starts_with('/')
        || input.contains('\\')
        || input.contains("//")
        || input
            .split('/')
            .any(|component| matches!(component, "." | ".."))
        || input
            .get(1..3)
            .is_some_and(|prefix| matches!(prefix, ":/" | ":\\"))
}

fn is_explicit_remote(input: &str) -> bool {
    // Don't send a partially typed SSH destination while the user pauses before the path.
    input.contains("://")
        || input
            .split_once(['@', ':'])
            .is_some_and(|(prefix, _)| !prefix.is_empty() && !prefix.contains('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository(provider: &str, name: &str) -> CloneSuggestion {
        CloneSuggestion {
            repo: RepositorySearchResult {
                name: name.into(),
                detail: "public".into(),
                clone_url: format!("https://{provider}/{name}.git").into(),
            },
            provider: Some(Provider {
                name: provider.into(),
                url: format!("https://{provider}/").into(),
            }),
        }
    }

    fn results(names: &[&str]) -> RepositorySearchResults {
        RepositorySearchResults {
            items: names
                .iter()
                .map(|name| repository("github.com", name).repo)
                .collect(),
            incomplete: false,
        }
    }

    #[test]
    fn filters_cached_titles_and_merges_new_repositories() {
        let mut cache = SearchCache::new("GitHub", git_hosting_providers::GITHUB_PUBLIC_BASE_URL);
        cache.insert(
            "studio/",
            results(&["studio/brush", "studio/canvas-kit", "studio/colors"]),
        );
        let mut suggestions = for_input("Studio/C");
        assert!(!cache.append_matches("Studio/C", &mut suggestions));
        rank(&mut suggestions, "Studio/C", None);
        assert_eq!(suggestions[0].repo.name, "studio/colors");
        assert_eq!(suggestions[0].provider.as_ref().unwrap().name, "GitHub");
        assert_eq!(suggestions[1].repo.name, "studio/canvas-kit");
        assert_eq!(suggestions.len(), 3);

        cache.insert("studio/c", results(&["studio/canvas-kit", "studio/canvas"]));
        let mut suggestions = for_input("Studio/C");
        assert!(cache.append_matches("Studio/C", &mut suggestions));
        rank(&mut suggestions, "Studio/C", None);
        assert_eq!(suggestions[0].repo.name, "studio/canvas");
        assert_eq!(suggestions[1].repo.name, "studio/colors");
        assert_eq!(suggestions[2].repo.name, "studio/canvas-kit");
        assert_eq!(suggestions.len(), 4);
    }

    #[test]
    fn cached_results_require_a_related_query_and_a_matching_title() {
        let mut cache = SearchCache::new("GitHub", git_hosting_providers::GITHUB_PUBLIC_BASE_URL);
        cache.insert("can", results(&["studio/brush", "studio/canvas"]));
        let mut suggestions = Vec::new();
        assert!(!cache.append_matches("brush", &mut suggestions));
        assert!(suggestions.is_empty());
        assert!(!cache.append_matches("canv", &mut suggestions));
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].repo.name, "studio/canvas");
    }

    #[test]
    fn limits_each_provider_after_ranking_the_full_page() {
        let mut suggestions = for_input("canvas");
        for i in 0..12 {
            suggestions.push(repository("gitlab.com", &format!("studio/canvas-{i}")));
        }
        suggestions.push(repository("gitlab.com", "studio/canvas"));
        suggestions.push(repository("github.com", "tools/canvas"));
        rank(&mut suggestions, "canvas", None);
        assert_eq!(suggestions[0].repo.name, "studio/canvas");
        assert_eq!(suggestions[1].repo.name, "tools/canvas");
        assert_eq!(suggestions.len(), MAX_RESULTS_PER_PROVIDER + 2);
        assert!(suggestions.last().unwrap().provider.is_none());
    }

    #[test]
    fn ranks_repository_names_across_providers() {
        let mut suggestions = for_input("CANVAS");
        append_unique(
            &mut suggestions,
            [
                repository("github.com", "design/palette"),
                repository("github.com", "tools/my-canvas"),
                repository("github.com", "tools/canvas-editor"),
                repository("gitlab.com", "design/team/canvas-kit"),
                repository("gitlab.com", "design/team/Canvas"),
            ],
        );
        rank(&mut suggestions, "CANVAS", None);
        assert_eq!(
            suggestions
                .iter()
                .map(|item| item.repo.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "design/team/Canvas",
                "design/team/canvas-kit",
                "tools/canvas-editor",
                "tools/my-canvas",
                "design/palette",
                "Clone entered repository",
            ]
        );
    }

    #[test]
    fn keeps_partial_paths_in_the_requested_namespace() {
        for query in [
            "Studio/",
            "Studio/c",
            "Studio/ca",
            "Studio/canvas",
            "Studio/c",
        ] {
            let mut suggestions = for_input(query);
            append_unique(
                &mut suggestions,
                [
                    repository("github.com", "studio-tools/canvas"),
                    repository("gitlab.com", "other/studio-canvas"),
                    repository("github.com", "studio/watercolors"),
                    repository("github.com", "studio/canvas-kit"),
                    repository("github.com", "studio/canvas"),
                ],
            );
            rank(&mut suggestions, query, None);
            assert_eq!(suggestions[0].repo.name, "studio/canvas", "{query}");
            assert_eq!(suggestions[1].repo.name, "studio/canvas-kit", "{query}");
            assert_eq!(suggestions.last().unwrap().repo.clone_url, query);
            assert!(
                suggestions
                    .iter()
                    .filter(|item| item.provider.is_some())
                    .all(|item| item.repo.name.starts_with("studio/"))
            );
            if query == "Studio/canvas" {
                assert_eq!(suggestions.len(), 3);
            }
        }
    }

    #[test]
    fn ranks_fuzzy_matches_without_dropping_free_text_results() {
        for (query, expected) in [("cnvs", "studio/canvas"), ("palette", "other/palette")] {
            let mut suggestions = for_input(query);
            append_unique(
                &mut suggestions,
                [
                    repository("github.com", "other/palette"),
                    repository("github.com", "studio/canvas-editor"),
                    repository("github.com", "studio/canvas"),
                ],
            );
            rank(&mut suggestions, query, None);
            assert_eq!(suggestions[0].repo.name, expected, "{query}");
            assert_eq!(suggestions.len(), 4);
            assert_eq!(suggestions[3].repo.clone_url, query);
        }
    }

    #[test]
    fn preserves_entered_repository_inputs() {
        assert!(for_input("  ").is_empty());

        for input in [
            "./repo ",
            "  ./repo",
            "zed-industries/zed",
            "https://github.com/zed-industries/zed",
            "../zed",
            "./zed",
            "/tmp/zed",
            "~/zed",
            r"C:\src\zed",
            "C:/zed",
            "C:src/zed",
            "g:team/repo.git",
            "git@github.com:zed-industries/zed.git",
            "deploy@code.example.com:team/repository.git",
            "ssh://git@github.com/zed-industries/zed.git",
        ] {
            assert_eq!(
                for_input(input)
                    .first()
                    .map(|suggestion| suggestion.repo.clone_url.as_ref()),
                Some(input),
                "{input}"
            );
        }
    }

    #[test]
    fn searches_only_provider_queries() {
        assert!(should_search_providers("owner/"));
        assert!(!should_search_providers("src//repo"));
        assert!(!should_search_providers("src///repo"));
        assert!(should_search_providers("owner/.github"));
        assert!(should_search_providers("owner/foo.bar"));
        assert!(should_search_providers("zed"));
        assert!(should_search_providers("zed-industries/zed"));
        assert!(!should_search_providers("ze"));
        assert!(!should_search_providers("中"));
        assert!(!should_search_providers("ré"));
        assert!(should_search_providers("rép"));
        assert!(!should_search_providers("../zed"));
        assert!(!should_search_providers("g:team/repo.git"));
        assert!(!should_search_providers("C:src/zed"));
        assert!(!should_search_providers(r"C:src\zed"));
        assert!(!should_search_providers(
            "https://github.com/zed-industries/zed"
        ));
        assert!(!should_search_providers(
            "git@github.com:zed-industries/zed"
        ));
    }

    #[test]
    fn deduplicates_provider_results() {
        let suggestion = repository("github.com", "zed-industries/zed");
        let mut suggestions = vec![suggestion.clone()];
        append_unique(&mut suggestions, [suggestion]);

        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].repo.name, "zed-industries/zed");
    }
}
