use std::{
    collections::HashMap,
    fmt,
    hash::BuildHasher as _,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use futures::{
    AsyncReadExt as _, FutureExt as _,
    future::{BoxFuture, WeakShared},
    lock::Mutex,
};
use gpui::SharedString;
use http_client::{
    AsyncBody, Builder, HttpClient, HttpRequestExt as _, RedirectPolicy, Request, StatusCode, Uri,
    http::{HeaderMap, response::Parts},
};
use settings::GitHostingProviderKind;
use time::{OffsetDateTime, format_description::well_known::Rfc2822};

type Pending = BoxFuture<'static, Result<Arc<[u8]>, String>>;

const REJECTED_TOKEN: &str = "Token rejected. Update GITHUB_TOKEN or GH_TOKEN and restart Zed.";

pub(super) fn request(url: &str) -> Builder {
    Request::get(url)
        .follow_redirects(RedirectPolicy::NoFollow)
        .timeout(Duration::from_secs(10))
}

pub(super) fn detail(visibility: &str, description: Option<String>) -> SharedString {
    match description {
        Some(description) => format!("{visibility} - {description}").into(),
        None => visibility.into(),
    }
}

// Provider instances outlive individual pickers and are shared across windows.
#[derive(Clone)]
pub(super) struct RepositorySearch {
    kind: GitHostingProviderKind,
    budgets: Arc<Mutex<HashMap<Option<u64>, Budget>>>,
}

impl fmt::Debug for RepositorySearch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RepositorySearch").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Budget {
    pending: HashMap<Uri, WeakShared<Pending>>,
    sent: Vec<Instant>,
    reservations: u64,
    limits: HashMap<u64, Limit>,
    throttles: u32,
    rejected: bool,
}

struct Limit {
    last_reservation: u64,
    resets_at: Instant,
}

impl RepositorySearch {
    pub(super) fn new(kind: GitHostingProviderKind) -> Self {
        Self {
            kind,
            budgets: Default::default(),
        }
    }

    pub(super) async fn send(
        &self,
        client: Arc<dyn HttpClient>,
        request: Builder,
    ) -> Result<Arc<[u8]>> {
        let request = request.body(AsyncBody::default())?;
        // Keep credentials separate without retaining the tokens.
        let pending = {
            let mut budgets = self.budgets.lock().await;
            let account = request
                .headers()
                .get("authorization")
                .map(|header| budgets.hasher().hash_one(header));
            let budget = budgets.entry(account).or_default();
            let uri = request.uri().clone();
            if let Some(pending) = budget.pending.get(&uri).and_then(WeakShared::upgrade) {
                pending
            } else {
                let id = budget.reserve(&self.kind, account.is_some(), Instant::now())?;
                let pending = self
                    .clone()
                    .fetch(account, id, client, request)
                    .boxed()
                    .shared();
                // The last picker to cancel must also drop the HTTP future.
                budget
                    .pending
                    .retain(|_, pending| pending.upgrade().is_some());
                if let Some(weak) = pending.downgrade() {
                    budget.pending.insert(uri, weak);
                }
                pending
            }
        };
        pending.await.map_err(anyhow::Error::msg)
    }

    async fn fetch(
        self,
        account: Option<u64>,
        reservation: u64,
        client: Arc<dyn HttpClient>,
        request: Request<AsyncBody>,
    ) -> Result<Arc<[u8]>, String> {
        // Transport errors may include the entire search URL.
        let response = client
            .send(request)
            .await
            .map_err(|_| "Could not reach the hosting service")?;
        let (parts, mut body) = response.into_parts();
        let status = parts.status;
        let http_error = || format!("HTTP {status}");
        if account.is_some() && status == StatusCode::UNAUTHORIZED {
            self.budgets
                .lock()
                .await
                .entry(account)
                .or_default()
                .rejected = true;
            return Err(REJECTED_TOKEN.into());
        }

        let secondary = if self.kind == GitHostingProviderKind::Github
            && status == StatusCode::FORBIDDEN
            && !parts.headers.contains_key("retry-after")
            && remaining(&parts.headers) != Some(0)
        {
            // Keep the hold if the picker goes away or the error body can't be read.
            {
                let mut budgets = self.budgets.lock().await;
                let budget = budgets.entry(account).or_default();
                let deadline = Instant::now() + budget.backoff();
                budget.set_limit(reservation, 0, deadline);
            }
            github_secondary_limit(&mut body)
                .await
                .map_err(|_| http_error())?
        } else {
            false
        };
        self.budgets
            .lock()
            .await
            .entry(account)
            .or_default()
            .record(&parts, reservation, secondary, Instant::now())?;
        if !status.is_success() {
            return Err(http_error());
        }
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes)
            .await
            .map_err(|_| "Could not read repository suggestions")?;
        Ok(bytes.into())
    }
}

async fn github_secondary_limit(body: &mut AsyncBody) -> Result<bool> {
    #[derive(serde::Deserialize)]
    struct GitHubError {
        message: String,
    }
    let mut bytes = Vec::new();
    body.take(8192).read_to_end(&mut bytes).await?;
    let error: GitHubError = serde_json::from_slice(&bytes)?;
    let message = error.message.to_lowercase();
    Ok(message.contains("rate limit") || message.contains("abuse detection"))
}

fn remaining(headers: &HeaderMap) -> Option<u64> {
    ["x-ratelimit-remaining", "ratelimit-remaining"]
        .into_iter()
        .filter_map(|name| headers.get(name)?.to_str().ok()?.parse().ok())
        .min()
}

impl Budget {
    fn backoff(&self) -> Duration {
        Duration::from_secs(60 * 2_u64.pow(self.throttles.min(4)))
    }

    fn paused_until(&self) -> Option<Instant> {
        self.limits
            .values()
            .filter(|limit| self.reservations >= limit.last_reservation)
            .map(|limit| limit.resets_at)
            .max()
    }

    fn reserve(
        &mut self,
        kind: &GitHostingProviderKind,
        authenticated: bool,
        now: Instant,
    ) -> Result<u64> {
        anyhow::ensure!(!self.rejected, REJECTED_TOKEN);
        let (limit, window) = match kind {
            GitHostingProviderKind::Github => {
                (if authenticated { 30 } else { 10 }, Duration::from_secs(60))
            }
            // GitLab.com's anonymous limit is stricter than its projects limit.
            GitHostingProviderKind::Gitlab => (60, Duration::from_secs(3600)),
            _ => anyhow::bail!("Repository search is unavailable for this provider"),
        };
        self.sent.retain(|sent| now.duration_since(*sent) < window);
        self.limits.retain(|_, limit| limit.resets_at > now);
        let mut resume = self.paused_until();
        if self.sent.len() >= limit
            && let Some(first) = self.sent.first()
        {
            resume = resume.max(Some(*first + window));
        }
        if let Some(until) = resume.filter(|until| *until > now) {
            let seconds = (until - now).as_secs_f64().ceil() as u64;
            anyhow::bail!("Rate limited. Try again in {seconds}s");
        }
        self.sent.push(now);
        self.reservations += 1;
        Ok(self.reservations)
    }

    fn set_limit(&mut self, reservation: u64, remaining: u64, resets_at: Instant) {
        // Count from the original request so a late reply cannot refund a cancelled one.
        self.limits.insert(
            reservation,
            Limit {
                last_reservation: reservation.saturating_add(remaining),
                resets_at,
            },
        );
    }

    fn record(
        &mut self,
        response: &Parts,
        reservation: u64,
        secondary: bool,
        now: Instant,
    ) -> Result<(), String> {
        // A permission denial must release only its own provisional hold.
        self.limits.remove(&reservation);
        let status = response.status;
        let headers = &response.headers;
        let header = |name: &str| headers.get(name)?.to_str().ok();
        let date = |value: &str| OffsetDateTime::parse(value, &Rfc2822).ok();
        let wall = header("date")
            .and_then(date)
            .unwrap_or_else(OffsetDateTime::now_utc);
        let reset = header("x-ratelimit-reset")
            .or_else(|| header("ratelimit-reset"))
            .and_then(|value| OffsetDateTime::from_unix_timestamp(value.parse().ok()?).ok())
            .map(|at| Duration::try_from(at - wall).unwrap_or_default());
        let remaining = remaining(headers);
        let retry = header("retry-after").and_then(|value| {
            value
                .parse()
                .ok()
                .map(Duration::from_secs)
                .or_else(|| (date(value)? - wall).try_into().ok())
        });
        let exhausted = remaining == Some(0);
        let throttled = match status {
            StatusCode::TOO_MANY_REQUESTS => true,
            StatusCode::FORBIDDEN => secondary || exhausted || headers.contains_key("retry-after"),
            StatusCode::SERVICE_UNAVAILABLE => retry.is_some(),
            _ => false,
        };
        if !throttled && !exhausted {
            if status.is_success() {
                if let Some(count) = remaining {
                    let deadline = reset
                        .and_then(|delay| now.checked_add(delay))
                        .unwrap_or(now + Duration::from_secs(60));
                    self.set_limit(reservation, count, deadline);
                }
                if self.paused_until().is_none_or(|until| until <= now) {
                    self.throttles = 0;
                }
            }
            return Ok(());
        }

        let fallback = self.backoff();
        let mut delay = retry
            .max(reset.filter(|_| exhausted))
            .filter(|delay| !delay.is_zero())
            .unwrap_or(fallback);
        if throttled && self.throttles > 0 {
            delay = delay.max(fallback);
        }
        self.set_limit(
            reservation,
            0,
            now.checked_add(delay).unwrap_or(now + fallback),
        );
        if throttled {
            self.throttles = self.throttles.saturating_add(1);
            return Err("Rate limited. Try again later".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{TryStreamExt as _, channel::oneshot, executor::block_on, stream};
    use git::GitHostingProvider;
    use http_client::{FakeHttpClient, RequestTimeout, Response};
    use settings::GitHostingProviderKind::{Github, Gitlab};
    use url::Url;

    const DATE: &str = "Thu, 01 Jan 1970 00:00:10 GMT";

    #[test]
    fn repository_search_only_contacts_public_hosts() {
        check_provider(crate::Github::public_instance(), crate::Github::new);
        check_provider(crate::Gitlab::public_instance(), crate::Gitlab::new);
    }

    fn check_provider<P: GitHostingProvider + Sync>(public: P, custom: impl Fn(String, Url) -> P) {
        assert!(public.supports_repository_search());
        let client = FakeHttpClient::create(|request| async move {
            let extensions = request.extensions();
            assert_eq!(
                extensions.get::<RedirectPolicy>(),
                Some(&RedirectPolicy::NoFollow)
            );
            assert_eq!(
                extensions.get::<RequestTimeout>(),
                Some(&RequestTimeout(Duration::from_secs(10)))
            );
            Ok(Response::builder().status(403).body(AsyncBody::default())?)
        });
        let error = block_on(public.search_repositories("zed", client)).unwrap_err();
        assert_eq!(error.to_string(), "HTTP 403 Forbidden");

        let client = FakeHttpClient::create(|_| async { panic!("unexpected repository search") });
        let base_url = public.base_url();
        let host = base_url.host_str().unwrap();
        for url in [
            format!("https://{host}.example.com/"),
            format!("http://{host}/"),
            format!("https://{host}:8443/"),
            format!("https://{host}/group"),
            format!("https://{host}/group/"),
            format!("https://{host}/?q=x"),
            format!("https://{host}/#fragment"),
        ] {
            let provider = custom(public.name(), Url::parse(&url).unwrap());
            assert!(!provider.supports_repository_search(), "{url}");
            let results = block_on(provider.search_repositories("zed", client.clone())).unwrap();
            assert!(results.items.is_empty(), "{url}");
        }
    }

    fn response(status: u16, headers: &[(&str, &str)]) -> Parts {
        let mut builder = Response::builder().status(status);
        for &(name, value) in headers {
            builder = builder.header(name, value);
        }
        builder.body(()).unwrap().into_parts().0
    }

    #[test]
    fn rolling_limits_expire_one_request_at_a_time() {
        let now = Instant::now();
        for (kind, authenticated, limit, period) in [
            (Github, false, 10, 60),
            (Github, true, 30, 60),
            (Gitlab, false, 60, 3600),
        ] {
            let mut budget = Budget::default();
            let mut reserve = |at| budget.reserve(&kind, authenticated, at);
            for index in 0..limit {
                reserve(now + Duration::from_millis(index * 600)).unwrap();
            }
            let reset = now + Duration::from_secs(period);
            assert!(reserve(reset - Duration::from_millis(1)).is_err());
            reserve(reset).unwrap();
            assert!(reserve(reset).is_err());
        }
    }

    #[test]
    fn late_responses_cannot_refund_reservations_before_reset() {
        let now = Instant::now();
        for (kind, remaining, reset) in [
            (Github, "x-ratelimit-remaining", "x-ratelimit-reset"),
            (Gitlab, "ratelimit-remaining", "ratelimit-reset"),
        ] {
            let mut budget = Budget::default();
            let quota =
                |count| response(200, &[("date", DATE), (remaining, count), (reset, "110")]);
            let first = budget.reserve(&kind, false, now).unwrap();
            let second = budget.reserve(&kind, false, now).unwrap();
            budget.record(&quota("1"), second, false, now).unwrap();
            budget.reserve(&kind, false, now).unwrap();
            budget.record(&quota("9"), first, false, now).unwrap();
            assert_resume(&mut budget, kind, now + Duration::from_secs(100));
        }
    }

    #[test]
    fn server_deadlines_survive_late_success() {
        let now = Instant::now();
        for (status, remaining, reset, retry, date, seconds) in [
            (403, "0", "110", "5", DATE, 100),
            (403, "0", "0", "12", "invalid", 12),
            (429, "0", "30", "75", DATE, 75),
            (200, "0", "100", "", DATE, 90),
            (429, "1", "700", "Thu, 01 Jan 1970 00:02:00 GMT", DATE, 110),
            (429, "4", "88", "invalid", DATE, 60),
            (503, "1", "", "12", DATE, 12),
        ] {
            let mut budget = Budget::default();
            let first = budget.reserve(&Github, false, now).unwrap();
            let second = budget.reserve(&Github, false, now).unwrap();
            let limited = response(
                status,
                &[
                    ("x-ratelimit-remaining", remaining),
                    ("x-ratelimit-reset", reset),
                    ("retry-after", retry),
                    ("date", date),
                ],
            );
            assert_eq!(
                budget.record(&limited, second, false, now).is_ok(),
                status == 200
            );
            budget
                .record(&response(200, &[]), first, false, now)
                .unwrap();
            assert_resume(&mut budget, Github, now + Duration::from_secs(seconds));
        }
    }

    fn assert_resume(budget: &mut Budget, kind: GitHostingProviderKind, at: Instant) {
        let before = at - Duration::from_millis(1);
        assert!(budget.reserve(&kind, false, before).is_err());
        budget.reserve(&kind, false, at).unwrap();
    }

    #[test]
    fn permission_denials_release_only_their_own_holds() {
        let now = Instant::now();
        let mut budget = Budget::default();
        let first = budget.reserve(&Github, false, now).unwrap();
        let second = budget.reserve(&Github, false, now).unwrap();
        let third = budget.reserve(&Github, false, now).unwrap();
        budget.set_limit(first, 0, now + Duration::from_secs(60));
        budget.set_limit(second, 0, now + Duration::from_secs(40));
        let limited = response(429, &[("retry-after", "30")]);
        budget.record(&limited, third, false, now).unwrap_err();
        for (id, wait) in [(first, 40), (second, 30)] {
            budget.record(&response(403, &[]), id, false, now).unwrap();
            let error = budget.reserve(&Github, false, now).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("Rate limited. Try again in {wait}s")
            );
        }
    }

    #[test]
    fn repeated_throttles_back_off() {
        let mut budget = Budget::default();
        let mut now = Instant::now();
        for seconds in [60, 120, 240, 480, 960, 960] {
            let id = budget.reserve(&Github, false, now).unwrap();
            budget
                .record(&response(429, &[]), id, false, now)
                .unwrap_err();
            now += Duration::from_secs(seconds);
            assert_eq!(budget.limits[&id].resets_at, now);
        }
    }

    #[test]
    fn rejected_credentials_are_not_reused() {
        let search = RepositorySearch::new(Github);
        let client = FakeHttpClient::create(|request| async move {
            let status = match request.uri().path() {
                "/expired" => 401,
                "/fresh" => 200,
                _ => panic!("retried a rejected credential"),
            };
            Ok(Response::builder()
                .status(status)
                .body(AsyncBody::default())?)
        });
        let send = |path: &str, token: &str| {
            let request = request(path).header("authorization", token);
            block_on(search.send(client.clone(), request))
        };
        for path in ["/expired", "/another-query"] {
            assert_eq!(send(path, "old").unwrap_err().to_string(), REJECTED_TOKEN);
        }
        send("/fresh", "new").unwrap();
    }

    #[test]
    fn overlapping_searches_share_one_slot_and_cancellation_spends_the_next() {
        let search = RepositorySearch::new(Github);
        let (release, wait) = oneshot::channel::<()>();
        let wait = wait.shared();
        let client = FakeHttpClient::create(move |request| {
            let wait = wait.clone();
            async move {
                match request.uri().path() {
                    "/first" => Ok(Response::builder()
                        .header("x-ratelimit-remaining", "2")
                        .body(AsyncBody::default())?),
                    "/shared" => {
                        wait.await?;
                        Ok(Response::new(AsyncBody::from("results")))
                    }
                    "/cancel" => futures::future::pending().await,
                    _ => panic!("exceeded the server quota"),
                }
            }
        });
        let send = |path| search.send(client.clone(), request(path));
        block_on(send("/first")).unwrap();
        let mut first = send("/shared").boxed();
        let mut second = send("/shared").boxed();
        assert!(first.as_mut().now_or_never().is_none());
        assert!(second.as_mut().now_or_never().is_none());
        drop(first);
        release.send(()).unwrap();
        assert_eq!(block_on(second).unwrap().as_ref(), b"results");
        assert!(send("/cancel").now_or_never().is_none());
        assert!(block_on(send("/next")).is_err());
    }

    #[test]
    fn only_a_confirmed_permission_error_releases_a_github_hold() {
        for case in [
            "pending",
            "unreadable",
            "Resource not accessible",
            "Secondary rate limit",
            "Abuse detection",
        ] {
            let search = RepositorySearch::new(Github);
            let client = FakeHttpClient::create(move |request| async move {
                if request.uri().path() != "/first" {
                    return Ok(Response::new(AsyncBody::default()));
                }
                let body = match case {
                    "pending" => AsyncBody::from_reader(
                        stream::pending::<std::io::Result<Vec<u8>>>().into_async_read(),
                    ),
                    "unreadable" => {
                        let error = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
                        AsyncBody::from_reader(
                            stream::iter([Err::<Vec<u8>, _>(error)]).into_async_read(),
                        )
                    }
                    message => AsyncBody::from(serde_json::json!({"message": message}).to_string()),
                };
                Ok(Response::builder()
                    .status(403)
                    .header("x-ratelimit-remaining", "4")
                    .body(body)?)
            });
            let send = |path| search.send(client.clone(), request(path));
            let mut first = send("/first").boxed();
            let result = first.as_mut().now_or_never();
            if case == "pending" {
                assert!(result.is_none());
                assert!(matches!(send("/during").now_or_never(), Some(Err(_))));
            } else {
                result.unwrap().unwrap_err();
            }
            drop(first);
            let next = block_on(send("/after"));
            if case == "Resource not accessible" {
                next.unwrap();
            } else {
                assert!(next.unwrap_err().to_string().starts_with("Rate limited"));
            }
        }
    }

    #[test]
    fn transport_errors_omit_the_search_url() {
        let client = FakeHttpClient::create(|request| async move {
            anyhow::bail!("timeout for {}", request.uri())
        });
        let search = RepositorySearch::new(Github);
        let error = block_on(search.send(client, request("/?q=local-query"))).unwrap_err();
        assert!(!format!("{error:#}").contains("local-query"));
    }
}
