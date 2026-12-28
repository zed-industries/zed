use collections::{HashMap, HashSet, IndexMap};
use fuzzy_nucleo::{Case, StringMatch, StringMatchCandidate, StringMatchOptions, match_strings};
use gpui::SharedString;

const MAX_RESULTS_PER_PROVIDER: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CloneSuggestion {
    pub(crate) title: SharedString,
    pub(crate) detail: SharedString,
    pub(crate) repo_url: SharedString,
    pub(crate) provider: Option<SharedString>,
}

/// Results for one provider in the current picker.
#[derive(Default)]
pub(crate) struct SearchCache {
    searches: IndexMap<String, Vec<CloneSuggestion>>,
}

impl SearchCache {
    pub(crate) fn insert(&mut self, query: &str, results: Vec<CloneSuggestion>) {
        self.searches.insert(query.to_lowercase(), results);
    }

    /// Only an exact cache hit can skip the request. A broader search may have
    /// returned just the first page of repositories.
    pub(crate) fn append_matches(
        &self,
        query: &str,
        suggestions: &mut Vec<CloneSuggestion>,
    ) -> bool {
        let key = query.to_lowercase();
        let exact = self.searches.get(&key);
        if let Some(items) = exact {
            append_unique(suggestions, items.iter().cloned());
        }

        // Reuse matching titles as the user types or backspaces. Description
        // matches from another query do not necessarily match the new text.
        let mut related = Vec::new();
        let candidates = self.searches.iter().rev().filter_map(|(previous, items)| {
            (previous != &key && (key.starts_with(previous) || previous.starts_with(&key)))
                .then_some(items)
        });
        append_unique(&mut related, candidates.flatten().cloned());
        if !related.is_empty() {
            let matches = title_matches(&related, query);
            append_unique(
                suggestions,
                matches.into_iter().map(|m| related[m.candidate_id].clone()),
            );
        }
        exact.is_some()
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
    query.len() >= 3 && is_search_query(query)
}

fn append_unique(
    suggestions: &mut Vec<CloneSuggestion>,
    new_suggestions: impl IntoIterator<Item = CloneSuggestion>,
) {
    let mut seen = suggestions
        .iter()
        .map(|item| item.repo_url.clone())
        .collect::<HashSet<_>>();
    suggestions.extend(
        new_suggestions
            .into_iter()
            .filter(|item| seen.insert(item.repo_url.clone())),
    );
}

fn title_matches(suggestions: &[CloneSuggestion], query: &str) -> Vec<StringMatch> {
    let candidates = suggestions
        .iter()
        .enumerate()
        .filter(|(_, item)| item.provider.is_some())
        .map(|(index, item)| StringMatchCandidate::new(index, item.title.clone()))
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
                    .title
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
        suggestions.retain(|item| item.provider.is_none() || fuzzy_ranks.contains_key(&item.title));
    }

    // Prefer literal repository names and paths. Keep provider order for ties.
    let query = query.to_lowercase();
    suggestions.sort_by_cached_key(|item| {
        if item.provider.is_none() {
            return (5, 0);
        }
        let path = item.title.to_lowercase();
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
                fuzzy_ranks.get(&item.title).copied().unwrap_or(usize::MAX),
            )
        }
    });

    // Reserve a slot for an explicit selection even if new results outrank it.
    let mut counts = HashMap::default();
    if let Some(selected) = selected_repo_url
        && let Some(provider) = suggestions
            .iter()
            .find(|item| &item.repo_url == selected)
            .and_then(|item| item.provider.as_ref())
    {
        counts.insert(provider.clone(), 1);
    }
    suggestions.retain(|item| {
        let Some(provider) = &item.provider else {
            return true;
        };
        if selected_repo_url == Some(&item.repo_url) {
            return true;
        }
        let count = counts.entry(provider.clone()).or_insert(0);
        *count += 1;
        *count <= MAX_RESULTS_PER_PROVIDER
    });
}

impl CloneSuggestion {
    pub(crate) fn from_search_result(
        result: git::RepositorySearchResult,
        provider_name: &str,
    ) -> Self {
        Self {
            title: result.name,
            detail: result.detail,
            repo_url: result.clone_url,
            provider: Some(provider_name.into()),
        }
    }
}

fn entered_repository(input: &str) -> CloneSuggestion {
    let repo_url = SharedString::new(input);
    CloneSuggestion {
        title: SharedString::new_static("Clone entered repository"),
        detail: repo_url.clone(),
        repo_url,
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
        CloneSuggestion::from_search_result(
            git::RepositorySearchResult {
                name: name.into(),
                detail: "public".into(),
                clone_url: format!("https://{provider}/{name}.git").into(),
            },
            provider,
        )
    }

    #[test]
    fn filters_cached_titles_and_merges_new_repositories() {
        let mut cache = SearchCache::default();
        cache.insert(
            "studio/",
            vec![
                repository("github.com", "studio/brush"),
                repository("github.com", "studio/canvas-kit"),
                repository("github.com", "studio/colors"),
            ],
        );
        let mut suggestions = for_input("Studio/C");
        assert!(!cache.append_matches("Studio/C", &mut suggestions));
        rank(&mut suggestions, "Studio/C", None);
        assert_eq!(suggestions[0].title, "studio/colors");
        assert_eq!(suggestions[1].title, "studio/canvas-kit");
        assert_eq!(suggestions.len(), 3);

        cache.insert(
            "studio/c",
            vec![
                repository("github.com", "studio/canvas-kit"),
                repository("github.com", "studio/canvas"),
            ],
        );
        let mut suggestions = for_input("Studio/C");
        assert!(cache.append_matches("Studio/C", &mut suggestions));
        rank(&mut suggestions, "Studio/C", None);
        assert_eq!(suggestions[0].title, "studio/canvas");
        assert_eq!(suggestions[1].title, "studio/colors");
        assert_eq!(suggestions[2].title, "studio/canvas-kit");
        assert_eq!(suggestions.len(), 4);
    }

    #[test]
    fn cached_results_require_a_related_query_and_a_matching_title() {
        let mut cache = SearchCache::default();
        cache.insert(
            "can",
            vec![
                repository("github.com", "studio/brush"),
                repository("github.com", "studio/canvas"),
            ],
        );
        let mut suggestions = Vec::new();
        assert!(!cache.append_matches("brush", &mut suggestions));
        assert!(suggestions.is_empty());
        assert!(!cache.append_matches("canv", &mut suggestions));
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].title, "studio/canvas");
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
        assert_eq!(suggestions[0].title, "studio/canvas");
        assert_eq!(suggestions[1].title, "tools/canvas");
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
                .map(|item| item.title.as_ref())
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
            assert_eq!(suggestions[0].title, "studio/canvas", "{query}");
            assert_eq!(suggestions[1].title, "studio/canvas-kit", "{query}");
            assert_eq!(suggestions.last().unwrap().repo_url, query);
            assert!(
                suggestions
                    .iter()
                    .filter(|item| item.provider.is_some())
                    .all(|item| item.title.starts_with("studio/"))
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
            assert_eq!(suggestions[0].title, expected, "{query}");
            assert_eq!(suggestions.len(), 4);
            assert_eq!(suggestions[3].repo_url, query);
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
                    .map(|suggestion| suggestion.repo_url.as_ref()),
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
    fn converts_and_deduplicates_provider_results() {
        let result = git::RepositorySearchResult {
            name: "zed-industries/zed".into(),
            detail: "public".into(),
            clone_url: "https://github.com/zed-industries/zed.git".into(),
        };
        let suggestion = CloneSuggestion::from_search_result(result, "GitHub");
        let mut suggestions = vec![suggestion.clone()];
        append_unique(&mut suggestions, [suggestion]);

        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].title, "zed-industries/zed");
        assert_eq!(suggestions[0].provider.as_deref(), Some("GitHub"));
    }
}
