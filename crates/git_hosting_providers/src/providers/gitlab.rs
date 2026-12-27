use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use futures::AsyncReadExt;
use gpui::SharedString;
use http_client::{AsyncBody, HttpClient, HttpRequestExt, Request};
use regex::Regex;
use serde::Deserialize;
use url::Url;
use urlencoding::encode;

use git::{
    BuildCommitPermalinkParams, BuildPermalinkParams, GitHostingProvider, ParsedGitRemote,
    PullRequest, RemoteUrl, RepositorySearchResult,
};

fn merge_commit_reference_regex() -> &'static Regex {
    static MERGE_COMMIT_REFERENCE_REGEX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"See merge request [^\s]+!(\d+)").unwrap());
    &MERGE_COMMIT_REFERENCE_REGEX
}

fn squash_commit_reference_regex() -> &'static Regex {
    static SQUASH_COMMIT_REFERENCE_REGEX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\(!(\d+)\)$").unwrap());
    &SQUASH_COMMIT_REFERENCE_REGEX
}

use crate::{GITLAB_PUBLIC_BASE_URL, get_host_from_git_remote_url};

const REPOSITORY_SEARCH_TIMEOUT: Duration = Duration::from_secs(10);
// Public project searches are not ordered by relevance. Let the picker
// rank a full page of candidates before limiting the visible results.
const GITLAB_SEARCH_PAGE_SIZE: usize = 100;

#[derive(Debug, Deserialize)]
struct CommitDetails {
    author_email: String,
}

#[derive(Debug, Deserialize)]
struct AvatarInfo {
    avatar_url: String,
}

#[derive(Debug, Deserialize)]
struct GitlabRepository {
    path_with_namespace: String,
    http_url_to_repo: String,
    visibility: String,
    description: Option<String>,
}

impl From<GitlabRepository> for RepositorySearchResult {
    fn from(repository: GitlabRepository) -> Self {
        let detail = match repository.description {
            Some(description) => format!("{} - {description}", repository.visibility).into(),
            None => repository.visibility.into(),
        };
        Self {
            name: repository.path_with_namespace.into(),
            detail,
            clone_url: repository.http_url_to_repo.into(),
        }
    }
}

#[derive(Debug)]
pub struct Gitlab {
    name: String,
    base_url: Url,
}

impl Gitlab {
    pub fn new(name: impl Into<String>, base_url: Url) -> Self {
        Self {
            name: name.into(),
            base_url,
        }
    }

    pub fn public_instance() -> Self {
        Self::new("GitLab", Url::parse(GITLAB_PUBLIC_BASE_URL).unwrap())
    }

    pub fn from_remote_url(remote_url: &str) -> Result<Self> {
        let host = get_host_from_git_remote_url(remote_url)?;
        if host == "gitlab.com" {
            bail!("the GitLab instance is not self-hosted");
        }

        // TODO: detecting self hosted instances by checking whether "gitlab" is in the url or not
        // is not very reliable. See https://github.com/zed-industries/zed/issues/26393 for more
        // information.
        if !host.contains("gitlab") {
            bail!("not a GitLab URL");
        }

        Ok(Self::new(
            "GitLab Self-Hosted",
            Url::parse(&format!("https://{}", host))?,
        ))
    }

    async fn fetch_gitlab_commit_author(
        &self,
        repo_owner: &str,
        repo: &str,
        commit: &str,
        client: &Arc<dyn HttpClient>,
    ) -> Result<Option<AvatarInfo>> {
        let Some(host) = self.base_url.host_str() else {
            bail!("failed to get host from gitlab base url");
        };
        let project_path = format!("{}/{}", repo_owner, repo);
        let project_path_encoded = urlencoding::encode(&project_path);
        let url = format!(
            "https://{host}/api/v4/projects/{project_path_encoded}/repository/commits/{commit}"
        );

        let request = Request::get(&url)
            .header("Content-Type", "application/json")
            .follow_redirects(http_client::RedirectPolicy::FollowAll);

        let mut response = client
            .send(request.body(AsyncBody::default())?)
            .await
            .with_context(|| format!("error fetching GitLab commit details at {:?}", url))?;

        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).await?;

        if response.status().is_client_error() {
            let text = String::from_utf8_lossy(body.as_slice());
            bail!(
                "status error {}, response: {text:?}",
                response.status().as_u16()
            );
        }

        let body_str = std::str::from_utf8(&body)?;

        let author_email = serde_json::from_str::<CommitDetails>(body_str)
            .map(|commit| commit.author_email)
            .context("failed to deserialize GitLab commit details")?;

        let avatar_info_url = format!("https://{host}/api/v4/avatar?email={author_email}");

        let request = Request::get(&avatar_info_url)
            .header("Content-Type", "application/json")
            .follow_redirects(http_client::RedirectPolicy::FollowAll);

        let mut response = client
            .send(request.body(AsyncBody::default())?)
            .await
            .with_context(|| format!("error fetching GitLab avatar info at {:?}", url))?;

        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).await?;

        if response.status().is_client_error() {
            let text = String::from_utf8_lossy(body.as_slice());
            bail!(
                "status error {}, response: {text:?}",
                response.status().as_u16()
            );
        }

        let body_str = std::str::from_utf8(&body)?;

        serde_json::from_str::<Option<AvatarInfo>>(body_str)
            .context("failed to deserialize GitLab avatar info")
    }

    async fn search_public_repositories(
        &self,
        query: &str,
        http_client: Arc<dyn HttpClient>,
    ) -> Result<Vec<RepositorySearchResult>> {
        let mut url = self.base_url.join("api/v4/projects")?;
        url.query_pairs_mut()
            .append_pair("search", query)
            .extend_pairs(query.contains('/').then_some(("search_namespaces", "true")))
            .append_pair("simple", "true")
            .append_pair("order_by", "last_activity_at")
            .append_pair("sort", "desc")
            .append_pair("per_page", &GITLAB_SEARCH_PAGE_SIZE.to_string());

        let request = Request::get(url.as_str())
            .follow_redirects(http_client::RedirectPolicy::NoFollow)
            .timeout(REPOSITORY_SEARCH_TIMEOUT);
        let mut response = http_client
            .send(request.body(AsyncBody::default())?)
            .await
            .context("requesting GitLab repository suggestions")?;
        anyhow::ensure!(
            response.status().is_success(),
            "GitLab repository search returned HTTP {}",
            response.status(),
        );

        let mut body = Vec::new();
        response
            .body_mut()
            .read_to_end(&mut body)
            .await
            .context("reading GitLab repository suggestions")?;
        let repositories: Vec<GitlabRepository> =
            serde_json::from_slice(&body).context("parsing GitLab repository suggestions")?;

        Ok(repositories
            .into_iter()
            .take(GITLAB_SEARCH_PAGE_SIZE)
            .map(RepositorySearchResult::from)
            .collect())
    }
}

#[async_trait]
impl GitHostingProvider for Gitlab {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn base_url(&self) -> Url {
        self.base_url.clone()
    }

    fn supports_avatars(&self) -> bool {
        true
    }

    fn supports_repository_search(&self) -> bool {
        self.base_url.as_str() == GITLAB_PUBLIC_BASE_URL
    }

    async fn search_repositories(
        &self,
        query: &str,
        http_client: Arc<dyn HttpClient>,
    ) -> Result<Vec<RepositorySearchResult>> {
        if !self.supports_repository_search() {
            return Ok(Vec::new());
        }

        self.search_public_repositories(query, http_client).await
    }

    fn format_line_number(&self, line: u32) -> String {
        format!("L{line}")
    }

    fn format_line_numbers(&self, start_line: u32, end_line: u32) -> String {
        format!("L{start_line}-{end_line}")
    }

    fn parse_remote_url(&self, url: &str) -> Option<ParsedGitRemote> {
        let url = RemoteUrl::from_str(url).ok()?;

        let host = url.host_str()?;
        if host != self.base_url.host_str()? {
            return None;
        }

        let mut path_segments = url.path_segments()?.collect::<Vec<_>>();
        let repo = path_segments.pop()?.trim_end_matches(".git");
        let owner = path_segments.join("/");

        Some(ParsedGitRemote {
            owner: owner.into(),
            repo: repo.into(),
        })
    }

    fn build_commit_permalink(
        &self,
        remote: &ParsedGitRemote,
        params: BuildCommitPermalinkParams,
    ) -> Url {
        let BuildCommitPermalinkParams { sha } = params;
        let ParsedGitRemote { owner, repo } = remote;

        self.base_url()
            .join(&format!("{owner}/{repo}/-/commit/{sha}"))
            .unwrap()
    }

    fn build_permalink(&self, remote: ParsedGitRemote, params: BuildPermalinkParams) -> Url {
        let ParsedGitRemote { owner, repo } = remote;
        let BuildPermalinkParams {
            sha,
            path,
            selection,
        } = params;

        let mut permalink = self
            .base_url()
            .join(&format!("{owner}/{repo}/-/blob/{sha}/{path}"))
            .unwrap();
        if path.ends_with(".md") {
            permalink.set_query(Some("plain=1"));
        }
        permalink.set_fragment(
            selection
                .map(|selection| self.line_fragment(&selection))
                .as_deref(),
        );
        permalink
    }

    fn build_create_pull_request_url(
        &self,
        remote: &ParsedGitRemote,
        source_branch: &str,
    ) -> Option<Url> {
        let mut url = self
            .base_url()
            .join(&format!(
                "{}/{}/-/merge_requests/new",
                remote.owner, remote.repo
            ))
            .ok()?;

        let query = format!("merge_request%5Bsource_branch%5D={}", encode(source_branch));

        url.set_query(Some(&query));
        Some(url)
    }

    fn extract_pull_request(&self, remote: &ParsedGitRemote, message: &str) -> Option<PullRequest> {
        // A merge commit's "See merge request" trailer can appear anywhere in the
        // message, but the "(!123)" squash suffix only counts on the subject line:
        // a commit body may mention other merge requests.
        let capture = merge_commit_reference_regex()
            .captures(message)
            .or_else(|| squash_commit_reference_regex().captures(message.lines().next()?))?;
        let number = capture.get(1)?.as_str().parse::<u32>().ok()?;

        let mut url = self.base_url();
        let path = format!(
            "{}/{}/-/merge_requests/{}",
            remote.owner, remote.repo, number
        );
        url.set_path(&path);

        Some(PullRequest { number, url })
    }

    async fn commit_author_avatar_url(
        &self,
        repo_owner: &str,
        repo: &str,
        commit: SharedString,
        _author_email: Option<SharedString>,
        http_client: Arc<dyn HttpClient>,
    ) -> Result<Option<Url>> {
        let commit = commit.to_string();
        let avatar_url = self
            .fetch_gitlab_commit_author(repo_owner, repo, &commit, &http_client)
            .await?
            .map(|author| -> Result<Url, url::ParseError> {
                let mut url = Url::parse(&author.avatar_url)?;
                if let Some(host) = url.host_str() {
                    let size_query = if host.contains("gravatar") || host.contains("libravatar") {
                        Some("s=128")
                    } else if self
                        .base_url
                        .host_str()
                        .is_some_and(|base_host| host.contains(base_host))
                    {
                        Some("width=128")
                    } else {
                        None
                    };
                    url.set_query(size_query);
                }
                Ok(url)
            })
            .transpose()?;
        Ok(avatar_url)
    }
}

#[cfg(test)]
mod tests {
    use git::repository::repo_path;
    use http_client::{AsyncBody, FakeHttpClient, Response};
    use pretty_assertions::assert_eq;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    #[test]
    fn test_invalid_self_hosted_remote_url() {
        let remote_url = "https://gitlab.com/zed-industries/zed.git";
        let gitlab = Gitlab::from_remote_url(remote_url);
        assert!(gitlab.is_err());
    }

    #[test]
    fn test_repository_search_supports_only_public_gitlab() {
        assert!(Gitlab::public_instance().supports_repository_search());
        assert!(
            !Gitlab::new(
                "GitLab Self-Hosted",
                Url::parse("https://gitlab.example.com").expect("valid GitLab URL")
            )
            .supports_repository_search()
        );
    }

    #[test]
    fn test_search_repositories() {
        let http_client = FakeHttpClient::create(|request| async move {
            assert_eq!(
                request.uri().to_string(),
                "https://gitlab.com/api/v4/projects?search=zed+editor&simple=true&order_by=last_activity_at&sort=desc&per_page=100"
            );
            assert_eq!(
                request.extensions().get::<http_client::RedirectPolicy>(),
                Some(&http_client::RedirectPolicy::NoFollow)
            );
            Ok(Response::builder()
                .status(200)
                .body(AsyncBody::from(
                    r#"[{"path_with_namespace":"zed-industries/zed","http_url_to_repo":"https://gitlab.com/zed-industries/zed.git","visibility":"public","description":"Code at the speed of thought"}]"#,
                ))
                .expect("valid response"))
        });

        let results = futures::executor::block_on(
            Gitlab::public_instance().search_repositories("zed editor", http_client),
        )
        .expect("repository search should succeed");

        assert_eq!(
            results,
            vec![RepositorySearchResult {
                name: "zed-industries/zed".into(),
                detail: "public - Code at the speed of thought".into(),
                clone_url: "https://gitlab.com/zed-industries/zed.git".into(),
            }]
        );
    }

    #[test]
    fn test_search_repositories_includes_namespaces_for_namespaced_queries() {
        let http_client = FakeHttpClient::create(|request| async move {
            assert_eq!(
                request.uri().to_string(),
                "https://gitlab.com/api/v4/projects?search=zed-industries%2Fzed&search_namespaces=true&simple=true&order_by=last_activity_at&sort=desc&per_page=100"
            );
            Ok(Response::builder()
                .status(200)
                .body(AsyncBody::from(
                    r#"[{"path_with_namespace":"zed-industries/zed","http_url_to_repo":"https://gitlab.com/zed-industries/zed.git","visibility":"public"}]"#,
                ))
                .expect("valid response"))
        });

        let results = futures::executor::block_on(
            Gitlab::public_instance().search_repositories("zed-industries/zed", http_client),
        )
        .expect("repository search should succeed");
        assert_eq!(
            results,
            vec![RepositorySearchResult {
                name: "zed-industries/zed".into(),
                detail: "public".into(),
                clone_url: "https://gitlab.com/zed-industries/zed.git".into(),
            }]
        );
    }

    #[test]
    fn test_search_repositories_reports_http_errors() {
        let http_client = FakeHttpClient::create(|_| async move {
            Ok(Response::builder()
                .status(403)
                .body(AsyncBody::default())
                .expect("valid response"))
        });

        let error = futures::executor::block_on(
            Gitlab::public_instance().search_repositories("zed", http_client),
        )
        .expect_err("repository search should fail");

        assert_eq!(
            error.to_string(),
            "GitLab repository search returned HTTP 403 Forbidden"
        );
    }

    #[test]
    fn test_self_hosted_search_does_not_make_network_requests() {
        let request_sent = Arc::new(AtomicBool::new(false));
        let http_client = FakeHttpClient::create({
            let request_sent = request_sent.clone();
            move |_| {
                let request_sent = request_sent.clone();
                async move {
                    request_sent.store(true, Ordering::SeqCst);
                    anyhow::bail!("unexpected repository search request")
                }
            }
        });
        for base_url in [
            "https://gitlab.example.com",
            "https://gitlab.com/group/",
            "https://gitlab.com/group",
            "https://gitlab.com:8443/",
            "https://gitlab.com/#fragment",
        ] {
            let gitlab = Gitlab::new("Custom GitLab", Url::parse(base_url).unwrap());
            let results =
                futures::executor::block_on(gitlab.search_repositories("zed", http_client.clone()));
            assert!(!request_sent.load(Ordering::SeqCst), "{base_url}");
            assert!(!gitlab.supports_repository_search(), "{base_url}");
            assert!(results.unwrap().is_empty(), "{base_url}");
        }
    }

    #[test]
    fn test_parse_remote_url_given_ssh_url() {
        let parsed_remote = Gitlab::public_instance()
            .parse_remote_url("git@gitlab.com:zed-industries/zed.git")
            .unwrap();

        assert_eq!(
            parsed_remote,
            ParsedGitRemote {
                owner: "zed-industries".into(),
                repo: "zed".into(),
            }
        );
    }

    #[test]
    fn test_parse_remote_url_given_https_url() {
        let parsed_remote = Gitlab::public_instance()
            .parse_remote_url("https://gitlab.com/zed-industries/zed.git")
            .unwrap();

        assert_eq!(
            parsed_remote,
            ParsedGitRemote {
                owner: "zed-industries".into(),
                repo: "zed".into(),
            }
        );
    }

    #[test]
    fn test_parse_remote_url_given_self_hosted_ssh_url() {
        let remote_url = "git@gitlab.my-enterprise.com:zed-industries/zed.git";

        let parsed_remote = Gitlab::from_remote_url(remote_url)
            .unwrap()
            .parse_remote_url(remote_url)
            .unwrap();

        assert_eq!(
            parsed_remote,
            ParsedGitRemote {
                owner: "zed-industries".into(),
                repo: "zed".into(),
            }
        );
    }

    #[test]
    fn test_parse_remote_url_given_self_hosted_https_url_with_subgroup() {
        let remote_url = "https://gitlab.my-enterprise.com/group/subgroup/zed.git";
        let parsed_remote = Gitlab::from_remote_url(remote_url)
            .unwrap()
            .parse_remote_url(remote_url)
            .unwrap();

        assert_eq!(
            parsed_remote,
            ParsedGitRemote {
                owner: "group/subgroup".into(),
                repo: "zed".into(),
            }
        );
    }

    #[test]
    fn test_build_gitlab_permalink() {
        let permalink = Gitlab::public_instance().build_permalink(
            ParsedGitRemote {
                owner: "zed-industries".into(),
                repo: "zed".into(),
            },
            BuildPermalinkParams::new(
                "e6ebe7974deb6bb6cc0e2595c8ec31f0c71084b7",
                &repo_path("crates/editor/src/git/permalink.rs"),
                None,
            ),
        );

        let expected_url = "https://gitlab.com/zed-industries/zed/-/blob/e6ebe7974deb6bb6cc0e2595c8ec31f0c71084b7/crates/editor/src/git/permalink.rs";
        assert_eq!(permalink.to_string(), expected_url.to_string())
    }

    #[test]
    fn test_build_gitlab_permalink_with_single_line_selection() {
        let permalink = Gitlab::public_instance().build_permalink(
            ParsedGitRemote {
                owner: "zed-industries".into(),
                repo: "zed".into(),
            },
            BuildPermalinkParams::new(
                "e6ebe7974deb6bb6cc0e2595c8ec31f0c71084b7",
                &repo_path("crates/editor/src/git/permalink.rs"),
                Some(6..6),
            ),
        );

        let expected_url = "https://gitlab.com/zed-industries/zed/-/blob/e6ebe7974deb6bb6cc0e2595c8ec31f0c71084b7/crates/editor/src/git/permalink.rs#L7";
        assert_eq!(permalink.to_string(), expected_url.to_string())
    }

    #[test]
    fn test_build_gitlab_permalink_with_multi_line_selection() {
        let permalink = Gitlab::public_instance().build_permalink(
            ParsedGitRemote {
                owner: "zed-industries".into(),
                repo: "zed".into(),
            },
            BuildPermalinkParams::new(
                "e6ebe7974deb6bb6cc0e2595c8ec31f0c71084b7",
                &repo_path("crates/editor/src/git/permalink.rs"),
                Some(23..47),
            ),
        );

        let expected_url = "https://gitlab.com/zed-industries/zed/-/blob/e6ebe7974deb6bb6cc0e2595c8ec31f0c71084b7/crates/editor/src/git/permalink.rs#L24-48";
        assert_eq!(permalink.to_string(), expected_url.to_string())
    }

    #[test]
    fn test_build_gitlab_create_pr_url() {
        let remote = ParsedGitRemote {
            owner: "zed-industries".into(),
            repo: "zed".into(),
        };

        let provider = Gitlab::public_instance();

        let url = provider
            .build_create_pull_request_url(&remote, "feature/cool stuff")
            .expect("create PR url should be constructed");

        assert_eq!(
            url.as_str(),
            "https://gitlab.com/zed-industries/zed/-/merge_requests/new?merge_request%5Bsource_branch%5D=feature%2Fcool%20stuff"
        );
    }

    #[test]
    fn test_build_gitlab_self_hosted_permalink_from_ssh_url() {
        let gitlab =
            Gitlab::from_remote_url("git@gitlab.some-enterprise.com:zed-industries/zed.git")
                .unwrap();
        let permalink = gitlab.build_permalink(
            ParsedGitRemote {
                owner: "zed-industries".into(),
                repo: "zed".into(),
            },
            BuildPermalinkParams::new(
                "e6ebe7974deb6bb6cc0e2595c8ec31f0c71084b7",
                &repo_path("crates/editor/src/git/permalink.rs"),
                None,
            ),
        );

        let expected_url = "https://gitlab.some-enterprise.com/zed-industries/zed/-/blob/e6ebe7974deb6bb6cc0e2595c8ec31f0c71084b7/crates/editor/src/git/permalink.rs";
        assert_eq!(permalink.to_string(), expected_url.to_string())
    }

    #[test]
    fn test_build_gitlab_self_hosted_permalink_from_https_url() {
        let gitlab =
            Gitlab::from_remote_url("https://gitlab-instance.big-co.com/zed-industries/zed.git")
                .unwrap();
        let permalink = gitlab.build_permalink(
            ParsedGitRemote {
                owner: "zed-industries".into(),
                repo: "zed".into(),
            },
            BuildPermalinkParams::new(
                "b2efec9824c45fcc90c9a7eb107a50d1772a60aa",
                &repo_path("crates/zed/src/main.rs"),
                None,
            ),
        );

        let expected_url = "https://gitlab-instance.big-co.com/zed-industries/zed/-/blob/b2efec9824c45fcc90c9a7eb107a50d1772a60aa/crates/zed/src/main.rs";
        assert_eq!(permalink.to_string(), expected_url.to_string())
    }

    #[test]
    fn test_build_create_pull_request_url() {
        let remote = ParsedGitRemote {
            owner: "zed-industries".into(),
            repo: "zed".into(),
        };

        let github = Gitlab::public_instance();
        let url = github
            .build_create_pull_request_url(&remote, "feature/new-feature")
            .unwrap();

        assert_eq!(
            url.as_str(),
            "https://gitlab.com/zed-industries/zed/-/merge_requests/new?merge_request%5Bsource_branch%5D=feature%2Fnew-feature"
        );

        let base_url = Url::parse("https://gitlab.zed.com").unwrap();
        let github = Gitlab::new("GitLab Self-Hosted", base_url);
        let url = github
            .build_create_pull_request_url(&remote, "feature/new-feature")
            .expect("should be able to build pull request url");

        assert_eq!(
            url.as_str(),
            "https://gitlab.zed.com/zed-industries/zed/-/merge_requests/new?merge_request%5Bsource_branch%5D=feature%2Fnew-feature"
        );
    }

    #[test]
    fn test_extract_merge_request_from_squash_commit() {
        let remote = ParsedGitRemote {
            owner: "zed-industries".into(),
            repo: "zed".into(),
        };

        let provider = Gitlab::public_instance();

        // Test squash merge pattern: "commit message (!123)"
        let message = "Add new feature (!456)";
        let pull_request = provider.extract_pull_request(&remote, message).unwrap();

        assert_eq!(pull_request.number, 456);
        assert_eq!(
            pull_request.url.as_str(),
            "https://gitlab.com/zed-industries/zed/-/merge_requests/456"
        );
    }

    #[test]
    fn test_extract_merge_request_from_squash_commit_with_body() {
        let remote = ParsedGitRemote {
            owner: "zed-industries".into(),
            repo: "zed".into(),
        };

        let provider = Gitlab::public_instance();

        let message = "Add new feature (!456)\n\nLonger description of the change.";
        let pull_request = provider.extract_pull_request(&remote, message).unwrap();

        assert_eq!(pull_request.number, 456);
        assert_eq!(
            pull_request.url.as_str(),
            "https://gitlab.com/zed-industries/zed/-/merge_requests/456"
        );
    }

    #[test]
    fn test_extract_merge_request_ignores_reference_in_body() {
        let remote = ParsedGitRemote {
            owner: "zed-industries".into(),
            repo: "zed".into(),
        };

        let provider = Gitlab::public_instance();

        let message = "Add new feature (!50)\n\nFollow-up to the earlier attempt (!7)";
        let pull_request = provider.extract_pull_request(&remote, message).unwrap();

        assert_eq!(pull_request.number, 50);
    }

    #[test]
    fn test_extract_merge_request_prefers_merge_commit_reference() {
        let remote = ParsedGitRemote {
            owner: "zed-industries".into(),
            repo: "zed".into(),
        };

        let provider = Gitlab::public_instance();

        let message = "Follow up on review (!7)\n\nSee merge request zed-industries/zed!789";
        let pull_request = provider.extract_pull_request(&remote, message).unwrap();

        assert_eq!(pull_request.number, 789);
    }

    #[test]
    fn test_extract_merge_request_from_merge_commit() {
        let remote = ParsedGitRemote {
            owner: "zed-industries".into(),
            repo: "zed".into(),
        };

        let provider = Gitlab::public_instance();

        // Test standard merge commit pattern: "See merge request group/project!123"
        let message =
            "Merge branch 'feature' into 'main'\n\nSee merge request zed-industries/zed!789";
        let pull_request = provider.extract_pull_request(&remote, message).unwrap();

        assert_eq!(pull_request.number, 789);
        assert_eq!(
            pull_request.url.as_str(),
            "https://gitlab.com/zed-industries/zed/-/merge_requests/789"
        );
    }

    #[test]
    fn test_extract_merge_request_self_hosted() {
        let base_url = Url::parse("https://gitlab.my-company.com").unwrap();
        let provider = Gitlab::new("GitLab Self-Hosted", base_url);

        let remote = ParsedGitRemote {
            owner: "team".into(),
            repo: "project".into(),
        };

        let message = "Fix bug (!42)";
        let pull_request = provider.extract_pull_request(&remote, message).unwrap();

        assert_eq!(pull_request.number, 42);
        assert_eq!(
            pull_request.url.as_str(),
            "https://gitlab.my-company.com/team/project/-/merge_requests/42"
        );
    }

    #[test]
    fn test_extract_merge_request_no_match() {
        let remote = ParsedGitRemote {
            owner: "zed-industries".into(),
            repo: "zed".into(),
        };

        let provider = Gitlab::public_instance();

        // No MR reference in message
        let message = "Just a regular commit message";
        let pull_request = provider.extract_pull_request(&remote, message);

        assert!(pull_request.is_none());
    }
}
